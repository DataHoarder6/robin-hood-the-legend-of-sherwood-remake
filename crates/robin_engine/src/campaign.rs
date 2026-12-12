//! Campaign state singleton.
//!
//! Manages mission progression, gang membership, currency/values,
//! mission team selection, ARES state, and peasant names.
//!
//! This module covers pure state management; methods that depend on
//! engine callbacks (sound, UI, character spawning) live elsewhere.

use std::collections::BTreeSet;

use enum_map::{Enum, EnumMap, enum_map};
use serde::{Deserialize, Serialize};

use crate::achievement::{
    AchievementAggregationInput, AchievementAggregationPolicy, AchievementAggregationSummary,
    AchievementHistoryUpdate, AchievementId, AchievementRunContext, AchievementSet,
    AchievementUnlockPolicy, MissionAchievementResults,
};
use crate::campaign_history::{
    CampaignHistoryTotals, MissionAchievementAttestationError, MissionAttempt, MissionAttemptKey,
    MissionAttemptKind, MissionAttemptOutcome,
};
use crate::mission::{Mission, MissionEligibilityFailure, MissionStatus};
use crate::pc_status::{LIFEPOINTS_PC, PcStatus, Perk, SkillName};
use crate::player_profile::DifficultyLevel;
use crate::profiles::{CharacterProfileIdx, MissionType, ProfileManager};

pub mod skill_tree;

pub use skill_tree::{
    SkillEffect, SkillNode, SkillPurchaseState, SkillSet, SkillTreeRow, TOTAL_TREE_COST,
    skill_purchase_state, skill_tree_rows,
};

// ─── Reservist reintegration coefficients ────────────────────────

/// Experience-scale coefficient applied to a reservist's hand-to-hand
/// skill when they return to the gang.
pub const COEFFICIENT_RESERVIST_HAND_TO_HAND: f32 = 1.5;

/// Experience-scale coefficient applied to a reservist's bow skill when
/// they return to the gang.
pub const COEFFICIENT_RESERVIST_BOW: f32 = 1.5;

/// Life-point multiplier applied to a reservist's life when they
/// return to the gang.
pub const COEFFICIENT_RESERVIST_LIFE: f32 = 1.5;

// ─── Enums ───────────────────────────────────────────────────────

#[repr(u32)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub enum LevelResult {
    Completed = 0,
    Lost = 1,
    Retreat = 2,
}

#[repr(u32)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Enum,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub enum CampaignValue {
    Amulets = 0,
    Ransom = 1,
    Score = 2,
    Blazon = 3,
    LivingSoldiers = 4,
    DeadSoldiers = 5,
    MissionLength = 6,
    Custom1 = 7,
    Custom2 = 8,
    Custom3 = 9,
    Custom4 = 10,
    Custom5 = 11,
    Custom6 = 12,
    Custom7 = 13,
    Custom8 = 14,
    Custom9 = 15,
    Custom10 = 16,
    Custom11 = 17,
    Custom12 = 18,
    Custom13 = 19,
    Custom14 = 20,
    Custom15 = 21,
    Custom16 = 22,
    Custom17 = 23,
    Custom18 = 24,
    Custom19 = 25,
    Custom20 = 26,
}

impl CampaignValue {
    /// Map the script-facing custom-value ordinal (`0..20`) onto the
    /// campaign's canonical custom slots.
    pub fn custom(index: i32) -> Option<Self> {
        use CampaignValue::*;
        Some(match index {
            0 => Custom1,
            1 => Custom2,
            2 => Custom3,
            3 => Custom4,
            4 => Custom5,
            5 => Custom6,
            6 => Custom7,
            7 => Custom8,
            8 => Custom9,
            9 => Custom10,
            10 => Custom11,
            11 => Custom12,
            12 => Custom13,
            13 => Custom14,
            14 => Custom15,
            15 => Custom16,
            16 => Custom17,
            17 => Custom18,
            18 => Custom19,
            19 => Custom20,
            _ => return None,
        })
    }
}

pub const INITIAL_RANSOM: i32 = 100;

/// Maximum number of amulets a campaign can accumulate.  Once the
/// campaign's `CampaignValue::Amulets` counter reaches this, additional
/// amulet pickups are refused (see `engine::commands::is_pc_takable`).
pub const MAXIMUM_AMULETS_NUMBER: i32 = 10;

// ─── PC Description (simplified) ────────────────────────────────

/// A player character's dynamic state. The static profile data is
/// referenced by index into the ProfileManager.
#[derive(
    Debug,
    Clone,
    Default,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct PcDescription {
    /// Index into ProfileManager.characters (None = unlinked).
    pub character_profile_idx: Option<CharacterProfileIdx>,
    pub instanced: bool,
    /// Dynamic status: HP, skills, inventory.
    pub status: PcStatus,
    /// Nine-node skill tree ownership.  Additive field: pre-tree saves get an
    /// empty set and still report the four legacy `PcStatus` perk flags.
    #[serde(default)]
    pub skills: SkillSet,
}

impl PcDescription {
    /// Whether this character owns a skill-tree node.
    ///
    /// The bitmask is the canonical store for nodes bought through the tree;
    /// the legacy perk flags are a compatibility view for saves and commands
    /// written before the tree existed.
    pub fn has_skill(&self, node: SkillNode) -> bool {
        self.skills.has(node)
            || node
                .legacy_perk()
                .is_some_and(|perk| self.status.has_perk(perk))
    }

    /// Grant a node, writing both homes so the legacy command path and the
    /// mission-scoped `PcData` flags see the same purchase.
    pub fn grant_skill(&mut self, node: SkillNode) {
        self.skills.grant(node);
        if let Some(perk) = node.legacy_perk() {
            self.status.grant_perk(perk);
        }
    }
}

// ─── Perk purchase rows ─────────────────────────────────────────

/// Whether a perk row can be bought, and when it cannot, what stops it.
///
/// The authoritative purchase command derives the same state from the same
/// rule ([`perk_purchase_state`]), so the panel cannot explain a refusal the
/// engine would not make, or offer a row the engine would reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerkPurchaseState {
    /// Not owned, and the purse covers the cost without spending the clover
    /// the death save needs.
    Affordable,
    /// The character's campaign `PcStatus` already records this perk.
    Owned,
    /// The purse holds fewer clovers than the perk costs.
    Unaffordable,
    /// Paying would empty the purse.  A clover is what saves a VIP from a
    /// lethal blow, so a purchase never spends the last one.
    WouldSpendLastClover,
}

impl PerkPurchaseState {
    /// This row can be bought as it stands.
    pub const fn purchasable(self) -> bool {
        matches!(self, Self::Affordable)
    }
}

/// Clovers a purchase must leave in the purse.
///
/// The campaign's clover counter is the death save: a VIP PC survives a lethal
/// blow only while `CampaignValue::Amulets` is at least one.  Spending it would
/// trade the save for a perk, so every purchase keeps this many clovers back.
pub const MINIMUM_CLOVERS_AFTER_PURCHASE: i32 = 1;

/// The single purchase rule: what buying `perk` with `clovers` in the purse
/// would do, given whether the character already owns it.
///
/// Both [`perk_purchase_rows`] and the authoritative
/// [`campaign_purchase_perk`](crate::engine::EngineInner::campaign_purchase_perk)
/// ask this, so the row state and the refusal cannot drift apart.
pub fn perk_purchase_state(perk: Perk, clovers: i32, owned: bool) -> PerkPurchaseState {
    // Flat perks predate tiers and stay buyable without prerequisites, but
    // their price and clover floor now come from the one tree table.
    match skill_tree::skill_purchase_state_ignoring_prerequisites(
        SkillNode::from_perk(perk),
        clovers,
        owned,
    ) {
        SkillPurchaseState::Affordable => PerkPurchaseState::Affordable,
        SkillPurchaseState::Owned => PerkPurchaseState::Owned,
        SkillPurchaseState::Unaffordable => PerkPurchaseState::Unaffordable,
        SkillPurchaseState::WouldSpendLastClover => PerkPurchaseState::WouldSpendLastClover,
        SkillPurchaseState::PrerequisitesMissing => {
            unreachable!("a legacy perk has no tree prerequisites")
        }
    }
}

/// One purchasable perk on one campaign character.
///
/// This is presentation-neutral: the client turns `perk` into a localized
/// label and `character_name` is the campaign record's display name.  The
/// fields exist so the panel's enablement and row states can be asserted
/// without a renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerkPurchaseRow {
    /// Index into [`Campaign::characters`], the identity the purchase
    /// command takes.
    pub character_idx: u16,
    /// Campaign character name at the time the rows were built.
    pub character_name: String,
    pub perk: Perk,
    /// Clover cost from the single cost table, [`Perk::cost`].
    pub cost: i32,
    /// Buyable, or the reason it is not.
    pub state: PerkPurchaseState,
}

/// Build the perk panel's rows from campaign characters and the current
/// clover balance.
///
/// `character_names` runs parallel to `characters` and is the host-resolved
/// display name for each entry: `PcStatus::name` is empty for characters that
/// never spawned, while the label belongs to the profile the host loaded.
/// `clovers` is `CampaignValue::Amulets`, the same counter the purchase
/// command spends.
///
/// Pure so the "button enabled" and "row state" questions can be tested
/// without a campaign, a renderer or a window.
pub fn perk_purchase_rows(
    characters: &[PcDescription],
    character_names: &[String],
    clovers: i32,
) -> Vec<PerkPurchaseRow> {
    assert_eq!(
        characters.len(),
        character_names.len(),
        "perk purchase rows need one name per campaign character"
    );
    let mut rows = Vec::with_capacity(characters.len() * Perk::ALL.len());
    for (index, (character, name)) in characters.iter().zip(character_names).enumerate() {
        let character_idx = u16::try_from(index)
            .expect("campaign character index does not fit the purchase command's u16");
        for perk in Perk::ALL {
            rows.push(PerkPurchaseRow {
                character_idx,
                character_name: name.clone(),
                perk,
                cost: SkillNode::from_perk(perk).cost(),
                state: perk_purchase_state(perk, clovers, character.status.has_perk(perk)),
            });
        }
    }
    rows
}

// ─── Campaign ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, robin_state_hash_derive::StateHash)]
#[serde(transparent)]
#[derive(Default)]
pub struct CampaignValues(EnumMap<CampaignValue, i32>);

impl From<EnumMap<CampaignValue, i32>> for CampaignValues {
    fn from(values: EnumMap<CampaignValue, i32>) -> Self {
        Self(values)
    }
}

impl std::ops::Deref for CampaignValues {
    type Target = EnumMap<CampaignValue, i32>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for CampaignValues {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl crate::bitcode_adapters::NativeBitcode for CampaignValues {
    type Wire = Vec<i32>;

    fn to_wire(&self) -> Self::Wire {
        self.0.values().copied().collect()
    }

    fn from_wire(wire: Self::Wire) -> Self {
        let mut values = EnumMap::default();
        assert_eq!(
            wire.len(),
            values.values().len(),
            "native bitcode campaign-value count does not match this build"
        );
        for (slot, value) in values.values_mut().zip(wire) {
            *slot = value;
        }
        Self(values)
    }
}

crate::bitcode_adapters::impl_native_bitcode!(CampaignValues);

/// Finite campaign-map state restored after completed-mission practice.
///
/// Restart serialization cannot embed `Campaign` recursively, so this owns
/// every progression/reward field explicitly and deliberately excludes the
/// transient restart/practice checkpoints themselves.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct CampaignPracticeReturn {
    values: CampaignValues,
    deeds: crate::achievement::CampaignDeeds,
    ares: i8,
    missions: Vec<Mission>,
    accessible_mission_indices: Vec<usize>,
    pending_accessible_mission_indices: Vec<usize>,
    last_mission_idx: Option<usize>,
    current_mission_idx: Option<usize>,
    next_mission_idx: Option<usize>,
    blazon_mission_idx: Option<usize>,
    last_pseudo_mission_status: MissionStatus,
    last_pseudo_mission_id: u32,
    mission_attempt_sequence: u64,
    campaign_history_run_id: Option<u64>,
    characters: Vec<PcDescription>,
    gang_indices: Vec<usize>,
    reservist_indices: Vec<usize>,
    mission_team_indices: Vec<usize>,
    peasant_names: Vec<String>,
    reservists_are_back: bool,
    collected_relics: Vec<u32>,
    production_sectors: Vec<crate::sector_production::SectorProduction>,
}

/// Read-only projection of the exact campaign state retained for returning
/// from a completed-mission practice run. Replay admission uses this view to
/// validate the third campaign layer without cloning attacker-controlled
/// collections or exposing mutation of progression state.
#[derive(Clone, Copy)]
pub struct CampaignPracticeReturnView<'a> {
    pub history_replay_mission_idx: Option<usize>,
    pub ares: i8,
    pub missions: &'a [Mission],
    pub accessible_mission_indices: &'a [usize],
    pub pending_accessible_mission_indices: &'a [usize],
    pub last_mission_idx: Option<usize>,
    pub current_mission_idx: Option<usize>,
    pub next_mission_idx: Option<usize>,
    pub blazon_mission_idx: Option<usize>,
    pub mission_attempt_sequence: u64,
    pub campaign_history_run_id: Option<u64>,
    pub characters: &'a [PcDescription],
    pub gang_indices: &'a [usize],
    pub reservist_indices: &'a [usize],
    pub mission_team_indices: &'a [usize],
    pub peasant_names: &'a [String],
    pub collected_relics: &'a [u32],
    pub production_sectors: &'a [crate::sector_production::SectorProduction],
}

impl CampaignPracticeReturn {
    pub fn validation_view(&self) -> CampaignPracticeReturnView<'_> {
        let Self {
            values: _,
            deeds: _,
            ares,
            missions,
            accessible_mission_indices,
            pending_accessible_mission_indices,
            last_mission_idx,
            current_mission_idx,
            next_mission_idx,
            blazon_mission_idx,
            last_pseudo_mission_status: _,
            last_pseudo_mission_id: _,
            mission_attempt_sequence,
            campaign_history_run_id,
            characters,
            gang_indices,
            reservist_indices,
            mission_team_indices,
            peasant_names,
            reservists_are_back: _,
            collected_relics,
            production_sectors,
        } = self;
        CampaignPracticeReturnView {
            history_replay_mission_idx: None,
            ares: *ares,
            missions,
            accessible_mission_indices,
            pending_accessible_mission_indices,
            last_mission_idx: *last_mission_idx,
            current_mission_idx: *current_mission_idx,
            next_mission_idx: *next_mission_idx,
            blazon_mission_idx: *blazon_mission_idx,
            mission_attempt_sequence: *mission_attempt_sequence,
            campaign_history_run_id: *campaign_history_run_id,
            characters,
            gang_indices,
            reservist_indices,
            mission_team_indices,
            peasant_names,
            collected_relics,
            production_sectors,
        }
    }

    fn capture(campaign: &Campaign) -> Self {
        Self {
            values: campaign.values.clone(),
            deeds: campaign.deeds.clone(),
            ares: campaign.ares,
            missions: campaign.missions.clone(),
            accessible_mission_indices: campaign.accessible_mission_indices.clone(),
            pending_accessible_mission_indices: campaign.pending_accessible_mission_indices.clone(),
            last_mission_idx: campaign.last_mission_idx,
            current_mission_idx: campaign.current_mission_idx,
            next_mission_idx: campaign.next_mission_idx,
            blazon_mission_idx: campaign.blazon_mission_idx,
            last_pseudo_mission_status: campaign.last_pseudo_mission_status,
            last_pseudo_mission_id: campaign.last_pseudo_mission_id,
            mission_attempt_sequence: campaign.mission_attempt_sequence,
            campaign_history_run_id: campaign.campaign_history_run_id,
            characters: campaign.characters.clone(),
            gang_indices: campaign.gang_indices.clone(),
            reservist_indices: campaign.reservist_indices.clone(),
            mission_team_indices: campaign.mission_team_indices.clone(),
            peasant_names: campaign.peasant_names.clone(),
            reservists_are_back: campaign.reservists_are_back,
            collected_relics: campaign.collected_relics.clone(),
            production_sectors: campaign.production_sectors.clone(),
        }
    }

    fn restore(self, campaign: &mut Campaign) {
        campaign.values = self.values;
        campaign.deeds = self.deeds;
        campaign.ares = self.ares;
        campaign.missions = self.missions;
        campaign.accessible_mission_indices = self.accessible_mission_indices;
        campaign.pending_accessible_mission_indices = self.pending_accessible_mission_indices;
        campaign.last_mission_idx = self.last_mission_idx;
        campaign.current_mission_idx = self.current_mission_idx;
        campaign.next_mission_idx = self.next_mission_idx;
        campaign.blazon_mission_idx = self.blazon_mission_idx;
        campaign.last_pseudo_mission_status = self.last_pseudo_mission_status;
        campaign.last_pseudo_mission_id = self.last_pseudo_mission_id;
        campaign.mission_attempt_sequence = self.mission_attempt_sequence;
        campaign.campaign_history_run_id = self.campaign_history_run_id;
        campaign.history_replay_mission_idx = None;
        campaign.practice_return_snapshot = None;
        campaign.characters = self.characters;
        campaign.gang_indices = self.gang_indices;
        campaign.reservist_indices = self.reservist_indices;
        campaign.mission_team_indices = self.mission_team_indices;
        campaign.peasant_names = self.peasant_names;
        campaign.reservists_are_back = self.reservists_are_back;
        campaign.collected_relics = self.collected_relics;
        campaign.production_sectors = self.production_sectors;
        campaign.pre_mission_snapshot = None;
        campaign.pre_mission_rng_seed = None;
        campaign.pre_mission_sim_config = None;
        campaign.pre_mission_was_preselected = false;
    }
}

fn validate_attempt_history_storage(
    missions: &[Mission],
    mission_attempt_sequence: u64,
    campaign_history_run_id: Option<u64>,
) -> Result<(), String> {
    let mut sequences = std::collections::BTreeSet::new();
    let mut maximum_sequence = 0;
    let mut has_native_attempt = false;
    for (mission_index, mission) in missions.iter().enumerate() {
        mission.attempt_history().validate_schema().map_err(|version| {
            format!(
                "campaign mission {mission_index} has invalid or unsupported history schema {version}"
            )
        })?;
        for attempt in mission.attempt_history().attempts() {
            if !sequences.insert(attempt.sequence()) {
                return Err(format!(
                    "campaign attempt sequence {} is duplicated",
                    attempt.sequence()
                ));
            }
            maximum_sequence = maximum_sequence.max(attempt.sequence());
            has_native_attempt |=
                attempt.source() == crate::campaign_history::MissionAttemptSource::Native;
        }
    }
    if maximum_sequence != mission_attempt_sequence {
        return Err(format!(
            "campaign attempt sequence counter {mission_attempt_sequence} does not match maximum stored sequence {maximum_sequence}"
        ));
    }
    if u64::try_from(sequences.len()).ok() != Some(maximum_sequence) {
        return Err(format!(
            "campaign attempt sequence has gaps: {} stored record(s), maximum sequence {maximum_sequence}",
            sequences.len()
        ));
    }
    if has_native_attempt && campaign_history_run_id.is_none() {
        return Err("native campaign history has no run identity".to_string());
    }
    Ok(())
}

#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct Campaign<S: robin_util::state_hash::StateHash = Option<CampaignSnapshot>> {
    // ── Values / currency ──
    pub values: CampaignValues,
    pub deeds: crate::achievement::CampaignDeeds,
    pub ares: i8,

    // ── Missions ──
    pub missions: Vec<Mission>,
    /// Indices into `missions` for accessible missions.
    pub accessible_mission_indices: Vec<usize>,
    pub pending_accessible_mission_indices: Vec<usize>,

    pub last_mission_idx: Option<usize>,
    pub current_mission_idx: Option<usize>,
    pub next_mission_idx: Option<usize>,
    pub blazon_mission_idx: Option<usize>,
    pub last_pseudo_mission_status: MissionStatus,
    pub last_pseudo_mission_id: u32,

    /// Monotonic identifier for immutable attempt records in this campaign.
    pub mission_attempt_sequence: u64,
    /// Stable source identity used when promoting attempts into the active
    /// player's lifetime archive. Assigned by the first native terminal
    /// command and preserved by saves/replays.
    pub campaign_history_run_id: Option<u64>,
    /// A completed mission selected from history.  While set, terminal
    /// progression is restored from the normal pre-mission checkpoint and
    /// only the new immutable attempt is retained.
    pub history_replay_mission_idx: Option<usize>,
    /// Exact campaign progression/reward state from immediately before a
    /// completed mission was selected for practice. Kept separately from the
    /// normal restart image: restart relaunches practice, while terminal
    /// completion returns here.
    pub practice_return_snapshot: Option<CampaignPracticeReturn>,

    // ── Characters / gang ──
    pub characters: Vec<PcDescription>,
    /// Indices into `characters` for active gang members.
    pub gang_indices: Vec<usize>,
    /// Indices into `characters` for reservists.
    pub reservist_indices: Vec<usize>,
    /// Indices into `characters` for the upcoming mission team.
    pub mission_team_indices: Vec<usize>,

    pub peasant_names: Vec<String>,
    pub reservists_are_back: bool,

    // ── Collected relics (enum values stored as u32) ──
    pub collected_relics: Vec<u32>,

    /// Per-type production sectors.  Indexed by `sector_production::Type`
    /// (0..TYPE_NUMBER).  Created by `create_production_sectors` during
    /// campaign init; populated at runtime via `register_as_production_sector`
    /// / `add_production_point`.
    pub production_sectors: Vec<crate::sector_production::SectorProduction>,

    /// Pre-mission snapshot captured by [`Campaign::snapshot`] at mission
    /// start and consumed by [`Campaign::restore_snapshot`] when the
    /// player abandons / restarts.  Stored with campaign state so
    /// abandon/restart behavior survives save/load and rollback
    /// snapshots. The stored `CampaignSnapshot` instantiates this field with
    /// `()`, so snapshots cannot recursively contain another snapshot.
    pub pre_mission_snapshot: S,
    /// Authoritative simulation state immediately before mission selection.
    /// Kept beside the existing campaign restart snapshot so save-loaded
    /// `LevelRestart` can replay selection from the identical RNG position.
    pub pre_mission_rng_seed: Option<u64>,
    pub pre_mission_sim_config: Option<crate::engine::SimConfig>,
    /// Whether the restart snapshot already names the mission that should be
    /// constructed. Direct launches do not run campaign selection, so their
    /// restart path must rebuild that exact mission without selecting again.
    pub pre_mission_was_preselected: bool,
}

/// A campaign restart image with no nested restart image of its own.
pub type CampaignSnapshot = Campaign<()>;

impl<S: robin_util::state_hash::StateHash> Campaign<S> {
    /// Borrow admission-relevant state without cloning campaign collections.
    pub fn validation_view(&self) -> CampaignPracticeReturnView<'_> {
        CampaignPracticeReturnView {
            history_replay_mission_idx: self.history_replay_mission_idx,
            ares: self.ares,
            missions: &self.missions,
            accessible_mission_indices: &self.accessible_mission_indices,
            pending_accessible_mission_indices: &self.pending_accessible_mission_indices,
            last_mission_idx: self.last_mission_idx,
            current_mission_idx: self.current_mission_idx,
            next_mission_idx: self.next_mission_idx,
            blazon_mission_idx: self.blazon_mission_idx,
            mission_attempt_sequence: self.mission_attempt_sequence,
            campaign_history_run_id: self.campaign_history_run_id,
            characters: &self.characters,
            gang_indices: &self.gang_indices,
            reservist_indices: &self.reservist_indices,
            mission_team_indices: &self.mission_team_indices,
            peasant_names: &self.peasant_names,
            collected_relics: &self.collected_relics,
            production_sectors: &self.production_sectors,
        }
    }

    pub(crate) fn replace_snapshot<T: robin_util::state_hash::StateHash>(
        self,
        pre_mission_snapshot: T,
    ) -> Campaign<T> {
        let Self {
            values,
            deeds,
            ares,
            missions,
            accessible_mission_indices,
            pending_accessible_mission_indices,
            last_mission_idx,
            current_mission_idx,
            next_mission_idx,
            blazon_mission_idx,
            last_pseudo_mission_status,
            last_pseudo_mission_id,
            mission_attempt_sequence,
            campaign_history_run_id,
            history_replay_mission_idx,
            practice_return_snapshot,
            characters,
            gang_indices,
            reservist_indices,
            mission_team_indices,
            peasant_names,
            reservists_are_back,
            collected_relics,
            production_sectors,
            pre_mission_snapshot: _,
            pre_mission_rng_seed,
            pre_mission_sim_config,
            pre_mission_was_preselected,
        } = self;
        Campaign {
            values,
            deeds,
            ares,
            missions,
            accessible_mission_indices,
            pending_accessible_mission_indices,
            last_mission_idx,
            current_mission_idx,
            next_mission_idx,
            blazon_mission_idx,
            last_pseudo_mission_status,
            last_pseudo_mission_id,
            mission_attempt_sequence,
            campaign_history_run_id,
            history_replay_mission_idx,
            practice_return_snapshot,
            characters,
            gang_indices,
            reservist_indices,
            mission_team_indices,
            peasant_names,
            reservists_are_back,
            collected_relics,
            production_sectors,
            pre_mission_snapshot,
            pre_mission_rng_seed,
            pre_mission_sim_config,
            pre_mission_was_preselected,
        }
    }
}

impl CampaignSnapshot {
    fn into_campaign(self) -> Campaign {
        self.replace_snapshot(None)
    }
}

impl Default for Campaign {
    fn default() -> Self {
        // ARES starts at -1 and ransom is seeded to INITIAL_RANSOM so a
        // bare `Campaign::new()` already matches the post-constructor
        // state without requiring callers to invoke `reset()`.
        // `mission_team_indices` stays empty until `from_profiles` /
        // `reset` runs (it's seeded from the gang, which doesn't exist
        // on a default-constructed campaign).
        let mut values = enum_map! { _ => 0 };
        values[CampaignValue::Ransom] = INITIAL_RANSOM;
        Campaign {
            values: values.into(),
            deeds: Default::default(),
            ares: -1,
            missions: Vec::new(),
            accessible_mission_indices: Vec::new(),
            pending_accessible_mission_indices: Vec::new(),
            last_mission_idx: None,
            current_mission_idx: None,
            next_mission_idx: None,
            blazon_mission_idx: None,
            last_pseudo_mission_status: MissionStatus::Available,
            last_pseudo_mission_id: 0,
            mission_attempt_sequence: 0,
            campaign_history_run_id: None,
            history_replay_mission_idx: None,
            practice_return_snapshot: None,
            characters: Vec::new(),
            gang_indices: Vec::new(),
            reservist_indices: Vec::new(),
            mission_team_indices: Vec::new(),
            peasant_names: Vec::new(),
            reservists_are_back: false,
            collected_relics: Vec::new(),
            production_sectors: default_production_sectors(),
            pre_mission_snapshot: None,
            pre_mission_rng_seed: None,
            pre_mission_sim_config: None,
            pre_mission_was_preselected: false,
        }
    }
}

/// Build the `TYPE_NUMBER`-long production-sector array with each slot tagged
/// by its `Type`.
fn default_production_sectors() -> Vec<crate::sector_production::SectorProduction> {
    use crate::sector_production::{SectorProduction, Type};
    [
        Type::MakeArrow,
        Type::MakePurse,
        Type::MakeStone,
        Type::MakeApple,
        Type::MakeAle,
        Type::MakeLamblegg,
        Type::MakePlant,
        Type::MakeNet,
        Type::MakeWaspNest,
        Type::TrainBow,
        Type::TrainHandToHand,
        Type::Heal,
        Type::Relic,
    ]
    .into_iter()
    .map(SectorProduction::new)
    .collect()
}

/// Calculate post-mission peasant recruitment count from the "warcrime" ratio.
///
/// The ratio measures how many enemy soldiers the player left alive (mercy).
/// Difficulty modifies the penalty:
/// - Easy: halved penalty (`1.0 - 0.5 * (1.0 - ratio)`)
/// - Medium: unmodified
/// - Hard: doubled penalty (`1.0 - 2.0 * (1.0 - ratio)`), clamped to 0
///
/// Windows retail computes the complete fractional range contribution
/// before converting it to an integer:
/// `min_team + (u16)(warcrime * (max_team - min_team))`.
pub fn calculate_warcrime_recruitment(
    living_soldiers: u32,
    dead_soldiers: u32,
    difficulty: DifficultyLevel,
    min_new_team_members: u16,
    max_new_team_members: u16,
) -> u32 {
    let total = dead_soldiers + living_soldiers;
    // The Windows executable keeps this calculation in x87 extended
    // precision through the final conversion.
    let mut warcrime = if total != 0 {
        living_soldiers as f64 / total as f64
    } else {
        0.0f64
    };

    let carnage = difficulty.rules().carnage_percent as f64 / 100.0;
    if carnage != 1.0 {
        warcrime = 1.0 - carnage * (1.0 - warcrime);
        if warcrime < 0.0 {
            warcrime = 0.0;
        }
    }

    let range = max_new_team_members.saturating_sub(min_new_team_members);
    let bonus = (warcrime * range as f64) as u16;
    (min_new_team_members + bonus) as u32
}

/// A mission selection that would abandon a pending practice return.
///
/// The named refusal is surfaced by the command layer; the campaign stays
/// byte-for-byte unchanged so the original practice run can still restore
/// its checkpoint exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MissionSelectionError {
    #[error(
        "cannot select mission {requested} while a completed-mission practice return is pending"
    )]
    PracticeReturnPending { requested: usize },
    /// A Pseudo mission is a blazon campaign event, not a playable
    /// mission: it has no launchable level (`has_mission_level`) and a
    /// zero beam-me quota, so the Sherwood zone can never admit a team
    /// into it.
    #[error("cannot select pseudo mission {requested} as a playable mission")]
    PseudoMission { requested: usize },
}

/// Priority a mission gets on the campaign map, mirrored from
/// `campaign_map.rs::availability_rank`: an offered mission outranks a
/// replayable one, which outranks a locked one. Kept in the engine (rather than
/// importing the client crate) so [`Campaign::suggested_next_mission`] can
/// publish the game's own rank without a dependency cycle.
fn mission_availability_rank(campaign: &Campaign, mission_idx: usize) -> u8 {
    if campaign.is_mission_accessible(mission_idx) {
        0
    } else if campaign.is_mission_replayable(mission_idx) {
        1
    } else {
        2
    }
}

impl Campaign {
    /// Canonical missions actually won on this campaign path.
    ///
    /// The Original completes at H12/100% progression while many catalogue
    /// missions are optional or mutually exclusive. Requiring the whole
    /// catalogue would therefore make an all-missions achievement impossible.
    /// History replays can improve evidence for an existing path mission but
    /// never enlarge this set.
    pub fn required_achievement_mission_ids(&self, profiles: &ProfileManager) -> BTreeSet<u32> {
        self.required_achievement_mission_ids_through(profiles, u64::MAX)
    }

    /// Resolve the successful playable path no later than the frozen
    /// completion sequence. History replays are deliberately excluded.
    pub fn required_achievement_mission_ids_through(
        &self,
        profiles: &ProfileManager,
        completion_sequence: u64,
    ) -> BTreeSet<u32> {
        let mut required = BTreeSet::new();
        for mission in &self.missions {
            let profile = mission.profile(profiles);
            if !profile.mission_type.supports_mission_achievements() {
                continue;
            }
            let won_on_campaign_path = mission.attempt_history().attempts().iter().any(|attempt| {
                attempt.sequence() <= completion_sequence
                    && attempt.kind() == MissionAttemptKind::Campaign
                    && attempt.outcome() == MissionAttemptOutcome::Won
            });
            if !won_on_campaign_path {
                continue;
            }
            let mission_id = profile.id;
            assert_ne!(
                mission_id, 0,
                "campaign achievement envelope contains invalid mission ID zero"
            );
            assert!(
                required.insert(mission_id),
                "campaign achievement envelope contains duplicate mission ID {mission_id}"
            );
        }
        required
    }

    /// Whether the full campaign's H12 victory boundary has been crossed.
    /// A demo can reach 100% of its small catalogue without completing the game.
    pub fn achievement_envelope_complete(&self, profiles: &ProfileManager) -> bool {
        self.missions.iter().any(|mission| {
            mission.profile(profiles).id == 0x4948 && mission.status == MissionStatus::Won
        })
    }

    /// The mission the game would offer next, derived without mutating state.
    ///
    /// A committed Sherwood choice is authoritative, including a Pseudo
    /// committed as the blazon target. With no commit, an accessible
    /// Pseudo that is the current blazon candidate is authoritative too:
    /// it is the campaign event the player is collecting blazons for,
    /// even though it is never launched. Otherwise the highest-ranked
    /// accessible playable mission wins (offered before replayable before
    /// locked, catalogue order breaking ties). Sherwood itself is the HQ
    /// and is never suggested.
    pub fn suggested_next_mission(&self, profiles: &ProfileManager) -> Option<usize> {
        if let Some(idx) = self.next_mission_idx {
            return Some(idx);
        }
        if let Some(idx) = self.blazon_mission_idx
            && self.mission_is_pseudo(idx, profiles)
            && self.mission_can_be_offered(idx)
        {
            return Some(idx);
        }
        let sherwood_idx = self.get_sherwood_mission_idx();
        self.accessible_mission_indices
            .iter()
            .copied()
            .filter(|&idx| idx != sherwood_idx)
            .filter(|&idx| self.mission_can_be_offered(idx))
            .filter(|&idx| !self.mission_is_pseudo(idx, profiles))
            .min_by_key(|&idx| (mission_availability_rank(self, idx), idx))
    }

    /// Whether the mission at `mission_idx` is a Pseudo blazon event.
    ///
    /// A Pseudo may be committed as the blazon target: the HUD's
    /// ConvertPeasants choice sends `CampaignSelectNextMission`, then
    /// men-to-blazon mode, and conversion reads that commit. It must
    /// never be launched as a playable mission: it has no level and a
    /// zero beam-me quota, so Sherwood cannot admit a team into it (see
    /// [`crate::profiles::MissionProfile::has_mission_level`]).
    pub fn mission_is_pseudo(&self, mission_idx: usize, profiles: &ProfileManager) -> bool {
        self.missions.get(mission_idx).is_some_and(|mission| {
            mission.profile_idx.is_some_and(|pi| {
                profiles
                    .missions
                    .get(pi as usize)
                    .is_some_and(|p| p.mission_type == MissionType::Pseudo)
            })
        })
    }

    /// Whether the campaign has crossed the game's canonical H12 completion
    /// boundary. Delegates to the same envelope the achievement evidence uses
    /// so process observers never re-derive the stop condition themselves.
    pub fn is_complete(&self, profiles: &ProfileManager) -> bool {
        self.achievement_envelope_complete(profiles)
    }

    /// Derive campaign-level badges from immutable per-mission evidence.
    pub fn achievement_aggregation(
        &self,
        profiles: &ProfileManager,
    ) -> AchievementAggregationSummary {
        let required_ids = self.required_achievement_mission_ids(profiles);
        let envelope_complete = self.achievement_envelope_complete(profiles);
        AchievementAggregationSummary::from_inputs(|id| {
            let mut all_required_earned = 0_u32;
            let mut all_required_unverifiable = 0_u32;
            let mut any_earned = 0_u32;
            let mut any_unverifiable = 0_u32;
            let mut relevant_missions = 0_u32;
            for mission in &self.missions {
                let profile = mission.profile(profiles);
                if !profile.mission_type.supports_mission_achievements() {
                    continue;
                }
                let has_success = mission
                    .attempt_history()
                    .attempts()
                    .iter()
                    .any(|attempt| attempt.outcome() == MissionAttemptOutcome::Won);
                if !has_success {
                    continue;
                }
                relevant_missions = relevant_missions
                    .checked_add(1)
                    .expect("achievement-relevant mission count exceeds u32");
                let earned = mission.attested_achievement_badges().contains(id);
                let unverifiable = !earned && mission.achievement_evidence_incomplete(id);
                if earned {
                    any_earned = any_earned
                        .checked_add(1)
                        .expect("earned mission badge count exceeds u32");
                } else if unverifiable {
                    any_unverifiable = any_unverifiable
                        .checked_add(1)
                        .expect("unverifiable mission badge count exceeds u32");
                }
                if required_ids.contains(&profile.id) {
                    if earned {
                        all_required_earned = all_required_earned
                            .checked_add(1)
                            .expect("required earned mission count exceeds u32");
                    } else if unverifiable {
                        all_required_unverifiable = all_required_unverifiable
                            .checked_add(1)
                            .expect("required unverifiable mission count exceeds u32");
                    }
                }
            }
            let required_count = u32::try_from(required_ids.len())
                .expect("required campaign mission count exceeds u32");
            let (earned_missions, required_missions, unverifiable_missions) =
                match id.aggregation_policy() {
                    AchievementAggregationPolicy::AllRequiredMissions => (
                        all_required_earned,
                        required_count,
                        all_required_unverifiable,
                    ),
                    AchievementAggregationPolicy::MissionOnly => (0, 0, 0),
                    AchievementAggregationPolicy::AnyMissionOnce => (
                        u32::from(any_earned != 0),
                        u32::from(relevant_missions != 0),
                        u32::from(any_earned == 0 && any_unverifiable != 0),
                    ),
                };
            AchievementAggregationInput {
                envelope_complete,
                envelope_unverifiable: false,
                earned_missions,
                required_missions,
                unverifiable_missions,
            }
        })
    }

    pub fn earned_achievements(&self, profiles: &ProfileManager) -> AchievementSet {
        self.achievement_aggregation(profiles).earned()
    }

    pub fn mission_attempts(
        &self,
        mission_index: usize,
    ) -> Option<&[crate::campaign_history::MissionAttempt]> {
        self.missions
            .get(mission_index)
            .map(|mission| mission.attempt_history().attempts())
    }

    pub fn history_totals(&self) -> CampaignHistoryTotals {
        let mut totals = CampaignHistoryTotals::default();
        for attempt in self
            .missions
            .iter()
            .flat_map(|mission| mission.attempt_history().attempts())
        {
            totals.include(attempt);
        }
        totals
    }

    pub fn latest_mission_attempt(&self) -> Option<&crate::campaign_history::MissionAttempt> {
        self.missions
            .iter()
            .filter_map(|mission| mission.attempt_history().latest())
            .max_by_key(|attempt| attempt.sequence())
    }

    pub fn latest_mission_attempt_key(&self) -> Option<MissionAttemptKey> {
        let campaign_run_id = self.campaign_history_run_id?;
        self.latest_mission_attempt()
            .map(|attempt| attempt.key(campaign_run_id))
    }

    /// Attach the host eligibility decision to one exact frozen attempt.
    /// Identical repeats are idempotent; stale, foreign, or conflicting keys
    /// are rejected. This is the canonical awarded-badge mutation path.
    pub fn attest_mission_achievement_attempt(
        &mut self,
        key: MissionAttemptKey,
        policy: AchievementUnlockPolicy,
        context: AchievementRunContext,
        profiles: &ProfileManager,
    ) -> Result<AchievementHistoryUpdate, MissionAchievementAttestationError> {
        let expected_run_id = self
            .campaign_history_run_id
            .ok_or(MissionAchievementAttestationError::CampaignHasNoRunId)?;
        if key.campaign_run_id != expected_run_id {
            return Err(MissionAchievementAttestationError::CampaignRunMismatch {
                expected: expected_run_id,
                actual: key.campaign_run_id,
            });
        }

        let previously_earned = self.earned_achievements(profiles);
        for mission_index in 0..self.missions.len() {
            let attestation = self.missions[mission_index]
                .attempt_history
                .attest_achievements(key.sequence, policy, context)?;
            if let Some(attestation) = attestation {
                let mission_badges = self.missions[mission_index].achievement_badges();
                let now_earned = self.earned_achievements(profiles);
                return Ok(AchievementHistoryUpdate {
                    blockers: attestation.decision().blockers,
                    newly_earned: now_earned.difference(previously_earned),
                    mission_badges,
                });
            }
        }
        Err(MissionAchievementAttestationError::AttemptNotFound(key))
    }

    pub const fn history_replay_mission(&self) -> Option<usize> {
        self.history_replay_mission_idx
    }

    pub const fn history_run_id(&self) -> Option<u64> {
        self.campaign_history_run_id
    }

    /// Reject unsupported or internally inconsistent native history at every
    /// save/replay/network adoption boundary.
    pub fn validate_history_schema(&self) -> Result<(), String> {
        validate_attempt_history_storage(
            &self.missions,
            self.mission_attempt_sequence,
            self.campaign_history_run_id,
        )?;
        match (
            self.history_replay_mission_idx,
            self.practice_return_snapshot.as_ref(),
        ) {
            (None, None) => {}
            (Some(mission_index), Some(return_snapshot)) => {
                if mission_index >= self.missions.len() {
                    return Err(format!(
                        "history replay mission index {mission_index} is outside campaign mission count {}",
                        self.missions.len()
                    ));
                }
                validate_attempt_history_storage(
                    &return_snapshot.missions,
                    return_snapshot.mission_attempt_sequence,
                    return_snapshot.campaign_history_run_id,
                )
                .map_err(|error| format!("invalid practice return history: {error}"))?;
            }
            (Some(_), None) => {
                return Err("history replay is missing its practice return snapshot".to_string());
            }
            (None, Some(_)) => {
                return Err(
                    "campaign has a practice return snapshot without a history replay".to_string(),
                );
            }
        }
        Ok(())
    }

    /// Build the only supported incomplete history: evidence reconstructed
    /// while adopting a save written by the original game.
    ///
    /// Completed statuses outside the serialized recent-launch list retain
    /// their known aggregate outcome. Recent launches retain their exact
    /// order but an unknown outcome, because the legacy list did not serialize
    /// the result of each individual launch.
    pub fn reconstruct_original_save_history(&mut self, recent_launches: &[usize]) {
        self.deeds.complete_evidence = false;
        assert_eq!(
            self.mission_attempt_sequence, 0,
            "Original save history reconstruction requires an empty sequence"
        );
        assert!(
            self.missions
                .iter()
                .all(|mission| mission.attempt_history().attempts().is_empty()),
            "Original save history reconstruction requires empty mission histories"
        );
        assert!(
            recent_launches.len() <= 3,
            "Original save retained at most three recent mission launches"
        );
        for &mission_index in recent_launches {
            assert!(
                mission_index < self.missions.len(),
                "Original save recent mission index {mission_index} is out of range"
            );
        }

        for mission_index in 0..self.missions.len() {
            if recent_launches.contains(&mission_index) {
                continue;
            }
            let outcome = match self.missions[mission_index].status {
                MissionStatus::Won => Some(MissionAttemptOutcome::Won),
                MissionStatus::Lost => Some(MissionAttemptOutcome::Lost),
                MissionStatus::Available => None,
            };
            if let Some(outcome) = outcome {
                self.append_original_save_attempt(mission_index, outcome);
            }
        }
        for &mission_index in recent_launches {
            self.append_original_save_attempt(mission_index, MissionAttemptOutcome::Unknown);
        }
    }

    fn append_original_save_attempt(
        &mut self,
        mission_index: usize,
        outcome: MissionAttemptOutcome,
    ) {
        self.mission_attempt_sequence = self
            .mission_attempt_sequence
            .checked_add(1)
            .expect("campaign attempt sequence overflow during Original save import");
        self.missions[mission_index]
            .attempt_history
            .append(MissionAttempt::original_save_import(
                self.mission_attempt_sequence,
                outcome,
            ));
    }

    /// Append one native record. History replay restores the exact campaign
    /// state from before practice selection, preserving only the immutable
    /// attempt and any eligibility attestation attached to that attempt.
    pub fn record_mission_attempt(
        &mut self,
        mission_index: usize,
        outcome: MissionAttemptOutcome,
        completed_at_unix_seconds: Option<i64>,
        campaign_run_nonce: Option<u64>,
        duration_seconds: u32,
        config: crate::engine::SimConfig,
        stat: &crate::mission_stat::MissionStat,
        achievements: Option<MissionAchievementResults>,
    ) {
        let mission_count = self.missions.len();
        assert!(
            mission_index < mission_count,
            "cannot record attempt for mission index {mission_index}; campaign has {mission_count} missions"
        );
        let campaign_run_id = self
            .campaign_history_run_id
            .or(campaign_run_nonce)
            .expect("native campaign attempt requires a host-provided campaign run identity");
        let kind = if self.history_replay_mission_idx == Some(mission_index) {
            MissionAttemptKind::HistoryReplay
        } else {
            MissionAttemptKind::Campaign
        };

        if kind == MissionAttemptKind::HistoryReplay {
            let return_snapshot = self
                .practice_return_snapshot
                .take()
                .expect("history replay finished without its required pre-selection state");
            return_snapshot.restore(self);
        } else {
            assert!(
                self.practice_return_snapshot.is_none(),
                "ordinary campaign attempt retained a stray practice return state"
            );
        }
        self.campaign_history_run_id = Some(campaign_run_id);

        self.mission_attempt_sequence = self
            .mission_attempt_sequence
            .checked_add(1)
            .expect("campaign attempt sequence overflow");
        let attempt = MissionAttempt::native(
            self.mission_attempt_sequence,
            outcome,
            kind,
            completed_at_unix_seconds,
            duration_seconds,
            config,
            stat,
            achievements,
        );
        self.missions[mission_index].attempt_history.append(attempt);
    }

    pub fn mission_achievement_badges(&self, mission_index: usize) -> Option<AchievementSet> {
        self.missions
            .get(mission_index)
            .map(Mission::achievement_badges)
    }

    pub fn mission_best_achievement_result(
        &self,
        mission_index: usize,
        achievement: AchievementId,
    ) -> Option<crate::achievement::AchievementEvaluation> {
        self.missions
            .get(mission_index)
            .and_then(|mission| mission.best_achievement_result(achievement))
    }

    /// Create a new campaign from loaded profiles.
    pub fn from_profiles(profiles: &ProfileManager, difficulty: DifficultyLevel) -> Campaign {
        let mut campaign = Campaign {
            ..Default::default()
        };

        // Create missions from profiles
        for (i, mp) in profiles.missions.iter().enumerate() {
            let mut m = Mission::new();
            m.profile_idx = Some(i as u32);
            m.blazon_price = mp.blazon_price;
            campaign.missions.push(m);
        }

        // Create character-pool entries for every character profile.
        // Each entry is constructed with full pockets — ammo is seeded
        // from the profile's max-ammo values, then scaled by the active
        // player profile's difficulty tier.
        //
        // The original game starts the campaign with **only** "Robin
        // des bois" in the gang; recruitment of the rest happens later
        // through sector production, story events, and scripts.
        //
        // We still materialise a `PcDescription` for every character
        // profile so `get_character_by_profile` and index-based
        // recruitment (`add_new_peasant_to_gang`,
        // `rescue_pc_by_profile_name`) stay trivial — but
        // `gang_indices` is seeded with Robin alone so a fresh
        // campaign matches the "Robin alone in Sherwood" start.
        assert!(
            profiles.characters.len() > 1,
            "campaign init: need at least two character profiles (Robin Town + Robin Hood)"
        );
        let mut robin_char_idx: Option<usize> = None;
        for (i, cp) in profiles.characters.iter().enumerate() {
            campaign.characters.push(PcDescription {
                character_profile_idx: Some(CharacterProfileIdx(i as u32)),
                instanced: false,
                status: PcStatus::from_profile(cp, true, difficulty),
                skills: Default::default(),
            });
            if robin_char_idx.is_none() && cp.profile_name == "Robin des bois" {
                robin_char_idx = Some(i);
            }
        }
        // Locate Robin by profile name to tolerate reordering of the
        // character-profile list (the loader may or may not include
        // "Robin des villes"), falling back on fixed index 1 when the
        // name lookup fails — the assertion above guarantees that
        // index is populated.
        campaign.seed_initial_gang(robin_char_idx.unwrap_or(1));

        campaign
    }

    pub fn new() -> Self {
        Self::default()
    }

    fn seed_initial_gang(&mut self, robin_char_idx: usize) {
        self.gang_indices.clear();
        self.gang_indices.push(robin_char_idx);
    }

    // ── Pre-mission snapshot ──────────────────────────────────────

    /// Capture the current campaign state as the pre-mission snapshot.
    ///
    /// Called at mission start.  The snapshot lives in-memory on the
    /// campaign itself. Any previous snapshot is overwritten; the nested
    /// snapshot field is cleared so the stored state doesn't grow
    /// unboundedly across repeated mission starts.
    pub fn snapshot(&mut self) {
        let snap = self.clone().replace_snapshot(());
        self.pre_mission_snapshot = Some(snap);
    }

    /// Capture the campaign and the authoritative pre-selection simulation
    /// checkpoint as one restart boundary.
    pub fn snapshot_with_simulation(
        &mut self,
        rng_seed: u64,
        sim_config: crate::engine::SimConfig,
    ) {
        self.snapshot_with_simulation_mode(rng_seed, sim_config, false);
    }

    fn snapshot_with_simulation_mode(
        &mut self,
        rng_seed: u64,
        sim_config: crate::engine::SimConfig,
        preselected: bool,
    ) {
        self.pre_mission_rng_seed = Some(rng_seed);
        self.pre_mission_sim_config = Some(sim_config);
        self.pre_mission_was_preselected = preselected;
        self.snapshot();
    }

    /// Capture a direct/preselected mission boundary. Unlike the ordinary
    /// session boundary, restart must not run campaign selection again.
    pub fn snapshot_preselected_with_simulation(
        &mut self,
        rng_seed: u64,
        sim_config: crate::engine::SimConfig,
    ) {
        self.snapshot_with_simulation_mode(rng_seed, sim_config, true);
    }

    pub fn has_restart_simulation_checkpoint(&self) -> bool {
        self.pre_mission_snapshot.is_some()
            && self.pre_mission_rng_seed.is_some()
            && self.pre_mission_sim_config.is_some()
    }

    /// Required pre-selection checkpoint paired with the current snapshot.
    pub fn restart_simulation_checkpoint(&self) -> (u64, crate::engine::SimConfig) {
        (
            self.pre_mission_rng_seed
                .expect("campaign restart snapshot is missing its RNG checkpoint"),
            self.pre_mission_sim_config
                .expect("campaign restart snapshot is missing its SimConfig checkpoint"),
        )
    }

    /// Restore the pre-mission snapshot captured by [`Campaign::snapshot`].
    /// Called when the player abandons / restarts the mission.
    ///
    /// Returns `true` if a snapshot was available and applied.
    /// `profiles` (the `Arc<ProfileManager>`) is preserved across the
    /// restore so engine-side references remain valid.
    pub fn restore_snapshot(&mut self) -> bool {
        let Some(snap) = self.pre_mission_snapshot.take() else {
            return false;
        };
        *self = snap.into_campaign();
        true
    }

    // ── Values / currency ──

    pub fn get_value(&self, name: CampaignValue) -> i32 {
        self.values[name]
    }

    /// Refresh live purse slots at the currency mutation boundary. Inventory
    /// mutations separately enable or disable the action when ammo changes.
    pub(crate) fn update_purse_actions(
        &self,
        entities: &mut crate::entities::Entities,
        pc_ids: &[crate::element::EntityId],
        profiles: &crate::profiles::ProfileManager,
    ) {
        use crate::profiles::Action;

        let funded = self.get_value(CampaignValue::Ransom)
            >= crate::inventory::COINS_PER_PURSE as i32 * crate::inventory::COIN_VALUE as i32;
        for &id in pc_ids {
            let pc = entities
                .get_mut(id)
                .and_then(crate::element::Entity::pc_data_mut)
                .expect("purse update requires a live registered PC");
            let profile = profiles
                .get_character(pc.profile_index)
                .expect("purse update requires the PC character profile");
            let Some(slot) = crate::inventory::find_action_slot(profile, Action::Purse) else {
                continue;
            };
            let index = pc
                .campaign_description_index
                .expect("purse update requires the PC campaign description")
                as usize;
            let description = self
                .characters
                .get(index)
                .expect("purse update requires a valid campaign description");
            assert_eq!(description.character_profile_idx, Some(pc.profile_index));
            let disabled = !funded || description.status.get_ammo(Action::Purse) == 0;
            if disabled {
                if pc.current_action == Action::Purse {
                    pc.current_action = Action::NoAction;
                }
                if pc.saved_action == Action::Purse {
                    pc.saved_action = Action::NoAction;
                }
            }
            pc.disabled_actions[slot] = disabled;
        }
    }

    pub fn set_value(&mut self, name: CampaignValue, val: i32) {
        self.values[name] = val;
    }

    pub fn add_value(&mut self, name: CampaignValue, amount: i32) {
        self.values[name] += amount;
    }

    pub fn subtract_value(&mut self, name: CampaignValue, amount: i32) {
        self.values[name] -= amount;
    }

    /// Award experience to a PC's skill and report whether capacity changed.
    ///
    /// The engine caller applies the corresponding score through its live
    /// mission-value path so the campaign total and immutable attempt
    /// statistics advance together.
    #[must_use]
    pub fn add_pc_experience(
        &mut self,
        character_idx: usize,
        skill: crate::pc_status::SkillName,
        xp: u32,
    ) -> bool {
        let character_count = self.characters.len();
        let desc = self.characters.get_mut(character_idx).unwrap_or_else(|| {
            panic!(
                "PC experience references missing campaign character {character_idx}; campaign has {character_count} characters"
            )
        });
        let prev_capacity = desc.status.human_status.skill(skill).capacity;
        desc.status.human_status.add_experience(skill, xp);
        let new_capacity = desc.status.human_status.skill(skill).capacity;
        new_capacity != prev_capacity
    }

    // ── ARES ──

    pub fn get_ares(&self) -> i8 {
        self.ares
    }

    pub fn set_ares(&mut self, state: i8) {
        self.ares = state;
    }

    /// Set ARES state. A value of -1 means "no change" (keep old state).
    pub fn set_ares_conditional(&mut self, new_state: i8) {
        if new_state != -1 {
            self.ares = new_state;
        }
    }

    // ── Mission access ──

    /// Find a mission by its profile ID.
    pub fn get_mission(&self, profile_id: u32, profiles: &ProfileManager) -> Option<&Mission> {
        self.missions.iter().find(|m| {
            m.profile_idx
                .and_then(|idx| profiles.missions.get(idx as usize))
                .is_some_and(|p| p.id == profile_id)
        })
    }

    /// Count how many missions have been completed (won or lost).
    pub fn get_number_of_missions_done(&self) -> usize {
        self.missions.iter().filter(|m| m.is_done()).count()
    }

    /// Campaign progression percentage.
    /// Excludes Ambush/Tactical missions. Special-cases mission IDs
    /// 'DD' (D04) and 'IH' (H12) for 95%/100% overrides.
    pub fn get_progression(&self, profiles: &ProfileManager) -> u32 {
        let mut accomplished = 0u32;
        let mut total = 0u32;
        let mut d04_done = false;
        let mut h12_done = false;

        for m in &self.missions {
            let p = m.profile(profiles);
            if p.mission_type == MissionType::Ambush || p.mission_type == MissionType::Tactical {
                continue;
            }
            total += 1;
            if m.status == MissionStatus::Won {
                accomplished += 1;
                // Two-byte ID constants: 'DD' = 0x4444, 'IH' = 0x4948.
                match p.id {
                    0x4444 => d04_done = true, // 'DD'
                    0x4948 => h12_done = true, // 'IH'
                    _ => {}
                }
            }
        }

        if h12_done {
            100
        } else if d04_done {
            95
        } else {
            (100 * accomplished).checked_div(total).unwrap_or(0)
        }
    }

    // ── Gang management ──

    pub fn get_size_of_gang(&self) -> usize {
        self.gang_indices.len()
    }

    pub fn is_in_gang(&self, character_profile_idx: CharacterProfileIdx) -> bool {
        self.gang_indices.iter().any(|&gi| {
            self.characters
                .get(gi)
                .and_then(|c| c.character_profile_idx)
                == Some(character_profile_idx)
        })
    }

    /// Pick a random peasant from the gang that isn't yet instantiated
    /// in the current mission.  Prefers candidates whose
    /// `character_profile_idx` matches `preferred_profile_idx`; falls
    /// back to any non-VIP uninstanced gang member if none match.
    ///
    /// Returns the index into `self.characters` (the `PcDescription`
    /// slot), or `None` when the gang has no eligible peasant.
    pub fn get_random_peasant_from_gang(
        &self,
        sim: &crate::sim_rng::SimulationContext,
        preferred_profile_idx: Option<CharacterProfileIdx>,
        profiles: &ProfileManager,
    ) -> Option<usize> {
        let mut preferred: Vec<usize> = Vec::new();
        let mut others: Vec<usize> = Vec::new();
        for &gi in &self.gang_indices {
            let desc = match self.characters.get(gi) {
                Some(d) => d,
                None => continue,
            };
            if desc.instanced {
                continue;
            }
            let Some(cpi) = desc.character_profile_idx else {
                continue;
            };
            let is_vip = profiles
                .get_character(cpi)
                .expect("campaign character references missing profile")
                .vip;
            if is_vip {
                continue;
            }
            if preferred_profile_idx == Some(cpi) {
                preferred.push(gi);
            } else {
                others.push(gi);
            }
        }
        let pool = if !preferred.is_empty() {
            &preferred
        } else if !others.is_empty() {
            &others
        } else {
            return None;
        };
        let pick = crate::sim_rng::usize(
            sim,
            crate::sim_rng::RngSite::CampaignReinforcementPeasant,
            0..pool.len(),
        );
        Some(pool[pick])
    }

    /// Check if a character profile is in the gang and NOT instanced (still in Sherwood).
    pub fn is_in_sherwood(&self, character_profile_idx: CharacterProfileIdx) -> bool {
        self.gang_indices.iter().any(|&gi| {
            self.characters.get(gi).is_some_and(|desc| {
                desc.character_profile_idx == Some(character_profile_idx) && !desc.instanced
            })
        })
    }

    /// Add a character to the gang.
    pub fn add_to_gang(&mut self, char_idx: usize, profiles: &ProfileManager) {
        // VIP characters must not already be in the gang.
        if !self.gang_indices.contains(&char_idx)
            && let Some(desc) = self.characters.get(char_idx)
            && let Some(profile_idx) = desc.character_profile_idx
            && let Some(cp) = profiles.get_character(profile_idx)
        {
            debug_assert!(
                !cp.vip || !self.is_in_gang(profile_idx),
                "VIP character already in gang"
            );
        }
        if !self.gang_indices.contains(&char_idx) {
            self.gang_indices.push(char_idx);
        }
    }

    pub fn remove_from_gang(&mut self, char_idx: usize) {
        self.gang_indices.retain(|&i| i != char_idx);
    }

    pub fn move_to_reservists(&mut self, char_idx: usize) {
        self.remove_from_gang(char_idx);
        if !self.reservist_indices.contains(&char_idx) {
            self.reservist_indices.push(char_idx);
        }
    }

    /// Move a reservist back into the gang, applying the reintegration
    /// cost: experience is scaled by the reservist coefficients, life
    /// points are multiplied and clamped, inventory is cleared, and the
    /// Sherwood beam-me slot is released.
    ///
    /// If the character index is not actually a known reservist we
    /// still apply the list move (via [`Campaign::add_to_gang`]) but
    /// skip the stat mutations and emit a warning — stat side
    /// effects on a non-reservist would be wrong.
    pub fn move_to_gang(&mut self, char_idx: usize, profiles: &ProfileManager) {
        let was_reservist = self.reservist_indices.contains(&char_idx);
        self.reservist_indices.retain(|&i| i != char_idx);

        if was_reservist {
            if let Some(desc) = self.characters.get_mut(char_idx) {
                // Update fighting ability.
                desc.status
                    .human_status
                    .scale_experience(SkillName::HandToHand, COEFFICIENT_RESERVIST_HAND_TO_HAND);
                desc.status
                    .human_status
                    .scale_experience(SkillName::Bow, COEFFICIENT_RESERVIST_BOW);

                // Windows retail multiplies in floating point and converts
                // the completed value back to a signed 16-bit integer.
                desc.status.life_points =
                    (desc.status.life_points as f64 * COEFFICIENT_RESERVIST_LIFE as f64) as i16;
                if desc.status.life_points > LIFEPOINTS_PC {
                    desc.status.life_points = LIFEPOINTS_PC;
                }

                // Clear inventory.
                desc.status.reset_ammo();

                // Release Sherwood beam-me slot.
                desc.status.beam_me_index_in_sherwood = -1;
            } else {
                tracing::warn!(
                    "move_to_gang: reservist char_idx {char_idx} has no character description",
                );
            }
        }

        self.add_to_gang(char_idx, profiles);
    }

    // ── Mission team ──

    pub fn get_size_of_mission_team(&self) -> usize {
        self.mission_team_indices.len()
    }

    /// Character profile indices of all members of the upcoming mission team.
    pub fn mission_team_profile_indices(&self) -> Vec<CharacterProfileIdx> {
        self.mission_team_indices
            .iter()
            .filter_map(|&idx| self.characters.get(idx))
            .filter_map(|d| d.character_profile_idx)
            .collect()
    }

    pub fn add_to_mission_team(&mut self, char_idx: usize) {
        if !self.mission_team_indices.contains(&char_idx) {
            self.mission_team_indices.push(char_idx);
        }
    }

    pub fn remove_from_mission_team(&mut self, char_idx: usize) {
        self.mission_team_indices.retain(|&i| i != char_idx);
    }

    pub fn reset_mission_team(&mut self) {
        self.mission_team_indices.clear();
    }

    pub fn is_in_mission_team(&self, char_idx: usize) -> bool {
        self.mission_team_indices.contains(&char_idx)
    }

    /// Add all gang members to the mission team.
    pub fn add_all_to_mission_team(&mut self) {
        self.mission_team_indices.clear();
        self.mission_team_indices
            .extend_from_slice(&self.gang_indices);
    }

    // ── Character pool ──

    /// True if any `PcDescription` in the character pool already
    /// references the given character profile.  Used by
    /// [`Campaign::add_to_characters`] to enforce the VIP-uniqueness
    /// invariant.
    ///
    /// We deliberately query at the profile level only: descriptions
    /// are stored by profile index and there's no separate
    /// "this-exact-description" identity, so a per-profile check is
    /// the natural granularity for VIPs (where uniqueness is
    /// required) and is harmless for non-VIPs (where two peasants
    /// could legitimately share a profile).
    pub fn has_character_for_profile(&self, profile_idx: CharacterProfileIdx) -> bool {
        self.characters
            .iter()
            .any(|c| c.character_profile_idx == Some(profile_idx))
    }

    /// Find the character index (position in `self.characters`) for a given
    /// character profile index. Returns `None` if not found.
    pub fn get_character_by_profile(&self, profile_idx: CharacterProfileIdx) -> Option<usize> {
        self.characters
            .iter()
            .position(|c| c.character_profile_idx == Some(profile_idx))
    }

    /// Rescue a PC into the gang by profile name.
    ///
    /// Walks the character pool (which holds every potential recruit's
    /// description) looking for a matching profile name and adds them
    /// to the gang through `add_to_gang`.
    ///
    /// Returns `true` if the named profile was found and added (or was
    /// already in the gang — still counts as success).
    pub fn rescue_pc_by_profile_name(
        &mut self,
        name: &str,
        profiles: &ProfileManager,
        difficulty: DifficultyLevel,
    ) -> bool {
        // Find the character profile id matching the name (case-sensitive).
        let profile_idx = profiles.character_idx_by_name(name);
        let Some(profile_idx) = profile_idx else {
            tracing::warn!("rescue_pc_by_profile_name: no character profile named {name:?}");
            return false;
        };

        // Skip VIPs already in the gang.
        let is_vip = profiles
            .get_character(profile_idx)
            .expect("campaign character references missing profile")
            .vip;
        if is_vip && self.is_in_gang(profile_idx) {
            return true;
        }

        let char_idx = match self.get_character_by_profile(profile_idx) {
            Some(idx) => idx,
            None => {
                // Not yet in the character pool — materialise a
                // PcDescription with full, difficulty-scaled pockets.
                // The PRIS rescue-PC spawn path doesn't push to
                // `campaign.characters` up front, so we do it here.
                let cp = profiles
                    .get_character(profile_idx)
                    .expect("rescue_pc_by_profile_name: profile_idx just resolved from name");
                let desc = PcDescription {
                    character_profile_idx: Some(profile_idx),
                    instanced: false,
                    status: PcStatus::from_profile(cp, true, difficulty),
                    skills: Default::default(),
                };
                self.add_to_characters(desc, profiles)
            }
        };
        self.add_to_gang(char_idx, profiles);
        true
    }

    /// Add a `PcDescription` to the character pool. Returns the new index.
    /// VIP characters must not already exist in the pool.
    pub fn add_to_characters(&mut self, desc: PcDescription, profiles: &ProfileManager) -> usize {
        if let Some(profile_idx) = desc.character_profile_idx
            && let Some(cp) = profiles.get_character(profile_idx)
        {
            assert!(
                !cp.vip || !self.has_character_for_profile(profile_idx),
                "VIP character already in character pool"
            );
        }
        let idx = self.characters.len();
        self.characters.push(desc);
        idx
    }

    // ── Peasant names ──

    pub fn is_peasant_name_registered(&self, name: &str) -> bool {
        self.peasant_names.iter().any(|n| n == name)
    }

    pub fn register_peasant_name(&mut self, name: String) {
        self.peasant_names.push(name);
    }

    // ── Reservists ──

    pub fn are_reservists_back(&self) -> bool {
        self.reservists_are_back
    }

    pub fn set_reservists_back(&mut self, value: bool) {
        self.reservists_are_back = value;
    }

    // ── Relics ──

    pub fn add_relic(&mut self, relic_type: u32) {
        self.collected_relics.push(relic_type);
    }

    // ── Peasant recruitment ──

    /// Add a new peasant to the gang, or bring back a reservist (50% chance).
    /// `peasant_type`: index into non-VIP profiles (0-based). If `None` or
    /// out of range, picks randomly. Returns the character index in `self.characters`.
    pub fn add_new_peasant_to_gang(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        peasant_type: Option<u16>,
        profiles: &ProfileManager,
    ) -> usize {
        // 50% chance to bring back a reservist if any exist
        if !self.reservist_indices.is_empty()
            && crate::sim_rng::bool(sim, crate::sim_rng::RngSite::CampaignReservistReturn)
        {
            let reservist_pos = crate::sim_rng::usize(
                sim,
                crate::sim_rng::RngSite::CampaignReservistReturn,
                ..self.reservist_indices.len(),
            );
            let char_idx = self.reservist_indices[reservist_pos];
            self.move_to_gang(char_idx, profiles);
            self.reservists_are_back = true;
            return char_idx;
        }

        // Collect non-VIP character profile indices as candidates
        let candidates: Vec<CharacterProfileIdx> = profiles
            .characters
            .iter()
            .filter(|cp| !cp.vip)
            .map(|cp| CharacterProfileIdx(cp.index))
            .collect();

        assert!(!candidates.is_empty(), "No peasant profiles found");

        let chosen = match peasant_type {
            Some(t) if (t as usize) < candidates.len() => t as usize,
            _ => crate::sim_rng::usize(
                sim,
                crate::sim_rng::RngSite::CampaignNewPeasantType,
                ..candidates.len(),
            ),
        };

        let profile_idx = candidates[chosen];
        // Peasants join empty-handed (no full pockets), but the human
        // status seeds fighting/shooting from the profile so the new
        // recruit carries their base combat skills.
        let cp = profiles
            .get_character(profile_idx)
            .expect("add_new_peasant_to_gang: candidate profile missing");
        let desc = PcDescription {
            character_profile_idx: Some(profile_idx),
            instanced: false,
            status: PcStatus::from_profile(cp, false, sim.config().difficulty),
            skills: Default::default(),
        };
        let char_idx = self.add_to_characters(desc, profiles);
        self.add_to_gang(char_idx, profiles);
        char_idx
    }

    /// Post-mission peasant recruitment based on the "warcrime" ratio.
    ///
    /// Counts how many enemies the player left alive, applies a
    /// difficulty modifier, and recruits new peasants accordingly.
    ///
    /// Returns the number of new peasants added.
    pub fn recruit_post_mission_peasants(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        living_soldiers: u32,
        dead_soldiers: u32,
        difficulty: DifficultyLevel,
        profiles: &ProfileManager,
    ) -> u32 {
        let idx = self
            .current_mission_idx
            .expect("recruit_post_mission_peasants: no current mission");
        let profile = self.missions[idx].profile(profiles);
        let min_team = profile.min_new_team_members;
        let max_team = profile.max_new_team_members;

        let count = calculate_warcrime_recruitment(
            living_soldiers,
            dead_soldiers,
            difficulty,
            min_team,
            max_team,
        );

        self.set_reservists_back(false);
        for _ in 0..count {
            self.add_new_peasant_to_gang(sim, None, profiles);
        }
        // The caller is responsible for writing the new-peasant count
        // into the mission stats — we keep mission-stat mutation out
        // of this function.

        count
    }

    /// Consume blazons after a won mission.
    ///
    /// When the current mission is an ATTACK or TACTICAL mission and
    /// enough blazons have been collected, zeros the blazon campaign
    /// value. For TACTICAL missions, also marks the associated blazon
    /// (PSEUDO) mission as won.
    pub fn consume_blazons_post_mission(&mut self, profiles: &ProfileManager) {
        let blazon_idx = match self.blazon_mission_idx {
            Some(idx) => idx,
            None => return,
        };
        let current_idx = match self.current_mission_idx {
            Some(idx) => idx,
            None => return,
        };

        let current_type = self.missions[current_idx].profile(profiles).mission_type;
        let required = self.missions[blazon_idx]
            .profile(profiles)
            .number_of_blazons_to_win;
        let current_blazons = self.get_value(CampaignValue::Blazon);

        if current_blazons < required as i32 {
            return;
        }
        match current_type {
            MissionType::Attack => {
                self.set_value(CampaignValue::Blazon, 0);
            }
            MissionType::Tactical => {
                // Auto-complete the associated blazon (PSEUDO/ATTACK)
                // mission: zero blazons, mark the blazon mission done,
                // and drop it from the accessible list so the won
                // PSEUDO doesn't linger as a live candidate.
                self.set_value(CampaignValue::Blazon, 0);
                self.set_mission_done(true, Some(blazon_idx), profiles);
                self.remove_accessible_mission(blazon_idx);
            }
            _ => {}
        }
    }

    /// Auto-complete the PSEUDO blazon mission when enough blazons
    /// have been collected in Sherwood:
    ///
    /// 1. if `BLAZON_VALUE >= blazon_mission.to_win`, subtract the
    ///    win-requirement from the campaign value;
    /// 2. mark the blazon mission done (won);
    /// 3. remove it from the accessible list;
    /// 4. clear `next_mission_idx`;
    /// 5. re-derive accessible missions.
    ///
    /// Returns `true` when the cascade actually fired (caller should
    /// close any buy-blazon / mission-description windows and refresh
    /// the campaign map).
    pub fn try_consume_blazons_for_pseudo_in_sherwood(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        profiles: &ProfileManager,
    ) -> bool {
        let blazon_idx = match self.blazon_mission_idx {
            Some(idx) => idx,
            None => return false,
        };
        let profile = self.missions[blazon_idx].profile(profiles);
        if profile.mission_type != crate::profiles::MissionType::Pseudo {
            return false;
        }
        let collectable = profile.number_of_blazons_to_win as i32;
        let current = self.get_value(CampaignValue::Blazon);
        if current < collectable {
            return false;
        }
        self.add_value(CampaignValue::Blazon, -collectable);
        self.set_mission_done(true, Some(blazon_idx), profiles);
        self.remove_accessible_mission(blazon_idx);
        self.next_mission_idx = None;
        self.determine_accessible_missions(sim, profiles);
        true
    }

    /// Commit a blazon purchase: deduct ransom, bump blazon count,
    /// inflate the mission's next price, then run the Sherwood
    /// pseudo-mission consume cascade.  Runs on the campaign-map menu
    /// (no mission loaded), so engine-level side effects of
    /// `add_value` (CashWon jingle, mission_stat updates) are moot:
    /// Ransom's delta is negative and Blazon has no arm.
    ///
    /// Returns `true` when the cascade closed the buy screen — the
    /// caller uses that to short-circuit its post-buy update.
    pub fn buy_blazon(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        mission_index: usize,
        profiles: &ProfileManager,
    ) -> bool {
        let price = self.missions[mission_index].get_blazon_price() as i32;
        let mission_id = self.missions[mission_index].profile(profiles).id;
        let count = self.deeds.purchased_banners.entry(mission_id).or_default();
        *count = count
            .checked_add(1)
            .expect("banner purchase count overflow");
        self.add_value(CampaignValue::Ransom, -price);
        self.add_value(CampaignValue::Blazon, 1);
        self.missions[mission_index].increase_blazon_price(profiles);
        self.try_consume_blazons_for_pseudo_in_sherwood(sim, profiles)
    }

    // ── Mission team / requirements ──

    /// Whether the currently-selected next mission's requirements
    /// are fulfilled by the current `mission_team_indices`.
    ///
    /// The team must be non-empty, every `required_character` must
    /// appear in the team, and every `required_action` must be
    /// available on *some* team member.  Returns `true` when all
    /// gates are satisfied (so the Sherwood `StartMission` widget
    /// should be enabled).
    pub fn mission_requirements_met(&self, profiles: &ProfileManager) -> bool {
        let Some(next_idx) = self.next_mission_idx else {
            return false;
        };
        let Some(mission) = self.missions.get(next_idx) else {
            return false;
        };
        if self.mission_team_indices.is_empty() {
            return false;
        }

        let profile = mission.profile(profiles);

        // A Pseudo mission is a blazon-only campaign event: it has no
        // playable level and a zero beam-me quota, so the Sherwood zone
        // can never admit a team into it. It must never enable
        // StartMission, including when a restored save committed it.
        if profile.mission_type == MissionType::Pseudo {
            return false;
        }

        // Resolve the team's character profile indices once.
        let team_profile_ids: Vec<CharacterProfileIdx> = self
            .mission_team_indices
            .iter()
            .filter_map(|&char_idx| self.characters.get(char_idx))
            .filter_map(|desc| desc.character_profile_idx)
            .collect();

        // Required characters: every entry must appear in the team's
        // profile-id list.  Duplicate peasants are allowed, so we
        // don't de-dup here.
        for &required in &profile.required_character_indices {
            if !team_profile_ids.contains(&CharacterProfileIdx(required)) {
                return false;
            }
        }

        // Required actions: at least one team member must have the
        // action available.
        for &action in &profile.required_actions {
            let fulfilled = team_profile_ids.iter().any(|&pid| {
                character_satisfies_mission_action(
                    profiles
                        .get_character(pid)
                        .expect("campaign team member references missing profile"),
                    action,
                )
            });
            if !fulfilled {
                return false;
            }
        }

        true
    }

    // ── Rescue PCs (Win-mission recruitment) ──

    /// Per-mission rescue-PC table applied at mission Win.
    ///
    /// Each rescued PC is added via `rescue_pc_by_profile_name`.
    ///
    /// Returns the number of PCs actually added to the gang.
    pub fn rescue_pcs_for_current_mission_win(
        &mut self,
        profiles: &ProfileManager,
        difficulty: DifficultyLevel,
    ) -> usize {
        let idx = match self.current_mission_idx {
            Some(i) => i,
            None => return 0,
        };
        let filename = self.missions[idx]
            .profile(profiles)
            .mission_filename
            .clone();
        let names: &[&str] = match filename.as_str() {
            "S01_Not_VL" => &["Stutely", "Paysan A", "Paysan B", "Paysan C"],
            "S02_Lei_MP" => &["Will Ecarlate"],
            "S03_FoB_MP" => &["Petit Jean"],
            "S04_Der_EC" => &["Frere Tuck"],
            "S05_Yrk_EC" => &["Lady Marianne"],
            "H07_Not_MK" => &["Paysan A", "Paysan B", "Paysan C"],
            _ => &[],
        };
        let mut added = 0;
        for name in names {
            if self.rescue_pc_by_profile_name(name, profiles, difficulty) {
                added += 1;
            }
        }
        added
    }

    // ── Sherwood helper ──

    /// The Sherwood mission is always the first mission (index 0).
    pub fn get_sherwood_mission_idx(&self) -> usize {
        0
    }

    // ── Last pseudo mission status ───────────────────────────────────

    pub fn get_last_pseudo_mission_status(&self) -> MissionStatus {
        self.last_pseudo_mission_status
    }

    pub fn reset_last_pseudo_mission_status(&mut self) {
        self.last_pseudo_mission_status = MissionStatus::Available;
    }

    // ═══════════════════════════════════════════════════════════════
    // Pure-state mission-management methods
    // ═══════════════════════════════════════════════════════════════

    // ── set_mission_done ─────────────────────────────────────────────

    /// Mark a mission as won or lost, update ARES state accordingly.
    /// If `mission_idx` is `None`, operates on `current_mission_idx`.
    pub fn set_mission_done(
        &mut self,
        won: bool,
        mission_idx: Option<usize>,
        profiles: &ProfileManager,
    ) {
        let idx = mission_idx
            .or(self.current_mission_idx)
            .expect("set_mission_done: no mission to update");

        let ares_state;
        if won {
            ares_state = self.missions[idx]
                .ares_state_override
                .unwrap_or_else(|| self.missions[idx].profile(profiles).ares_state_succeeded);
            self.missions[idx].win();
        } else {
            ares_state = self.missions[idx].profile(profiles).ares_state_lost;
            self.missions[idx].lose();

            // Lose all blazons if this was the blazon mission
            if self.blazon_mission_idx == Some(idx) {
                self.set_value(CampaignValue::Blazon, 0);
            }
        }
        self.set_ares_conditional(ares_state);

        // Special pseudo mission tracking
        if self.blazon_mission_idx == Some(idx)
            && self.missions[idx].profile(profiles).mission_type == MissionType::Pseudo
        {
            self.last_pseudo_mission_id = self.missions[idx].profile(profiles).id;
            self.last_pseudo_mission_status = self.missions[idx].status;
        }
    }

    // ── determine_next_mission ───────────────────────────────────────

    /// Pick the next mission to play. Returns the mission index.
    /// If `next_mission_idx` is already set (chosen on the Sherwood map),
    /// uses that; otherwise runs `determine_accessible_missions`.
    pub fn determine_next_mission(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        profiles: &ProfileManager,
    ) -> usize {
        let sherwood_idx = self.get_sherwood_mission_idx();

        let mut refused_pseudo_idx: Option<usize> = None;
        if let Some(next_idx) = self.next_mission_idx
            && self.mission_is_pseudo(next_idx, profiles)
        {
            // A Pseudo may be committed as the blazon target while the
            // player is at Sherwood, but it has no playable level and a
            // zero beam-me quota, so determine_next_mission must never
            // launch it. Clear only the commit and fall through to the
            // no-commit derivation below, which returns to Sherwood and
            // leaves the Pseudo as the blazon candidate. The derivation
            // must not resurrect the singleton auto-launch either: the
            // player chose the blazon event, so autonomous selection of
            // the lone remaining playable mission would override that
            // choice and drop the Pseudo from the blazon slot.
            tracing::warn!(
                "Campaign: next mission {next_idx} is a Pseudo campaign event; refusing to \
                 launch it and re-deriving accessible missions from Sherwood"
            );
            self.next_mission_idx = None;
            refused_pseudo_idx = Some(next_idx);
        }

        if let Some(next_idx) = self.next_mission_idx {
            // Player already chose a mission on the Sherwood map
            self.last_mission_idx = self.current_mission_idx;
            self.current_mission_idx = Some(next_idx);
            self.next_mission_idx = None;
        } else {
            // A Pseudo blazon event pending before derivation: the
            // derivation's filters may drop it from the pool and clear
            // `blazon_mission_idx`, but the player's blazon choice must
            // survive. Capture it now; restore after derivation when
            // still offerable.
            let pending_pseudo_blazon = self.blazon_mission_idx.filter(|&idx| {
                self.mission_is_pseudo(idx, profiles) && self.mission_can_be_offered(idx)
            });

            // Determine missions that can be played
            self.determine_accessible_missions(sim, profiles);

            // Win pseudo missions that require zero blazons
            let empty_pseudo_indices: Vec<usize> = self
                .accessible_mission_indices
                .iter()
                .filter(|&&idx| {
                    let p = self.missions[idx].profile(profiles);
                    p.mission_type == MissionType::Pseudo && p.number_of_blazons_to_win == 0
                })
                .copied()
                .collect();
            for idx in empty_pseudo_indices {
                self.set_mission_done(true, Some(idx), profiles);
            }

            // The singleton shortcut is also suppressed while a Pseudo
            // blazon event is pending: Sherwood is where conversion
            // happens, and suggested_next_mission already ranks the
            // pending Pseudo above every playable mission. Launch
            // derivation must not contradict that ranking by silently
            // auto-launching past it.
            if refused_pseudo_idx.is_none()
                && pending_pseudo_blazon.is_none()
                && self.accessible_mission_indices.len() == 1
                && !self.missions[self.accessible_mission_indices[0]]
                    .profile(profiles)
                    .pass_through_hq
                && !self.mission_is_pseudo(self.accessible_mission_indices[0], profiles)
            {
                // Only one mission accessible & it doesn't pass through Sherwood
                self.add_all_to_mission_team();
                self.last_mission_idx = self.current_mission_idx;
                self.current_mission_idx = Some(self.accessible_mission_indices[0]);
            } else {
                // Go to Sherwood and choose a mission
                self.add_all_to_mission_team();
                self.last_mission_idx = self.current_mission_idx;
                self.current_mission_idx = Some(sherwood_idx);
            }

            // A refused or pending Pseudo stays the blazon candidate:
            // the derivation's filters may have dropped it from the
            // pool (location tie-break, chance filters), but the
            // player's blazon choice must survive. Restore it when
            // still offerable; a won Pseudo is progress, not a
            // candidate, and stays out.
            let blazon_candidate = refused_pseudo_idx.or(pending_pseudo_blazon);
            if let Some(pseudo_idx) = blazon_candidate
                && self.mission_can_be_offered(pseudo_idx)
                && self.blazon_mission_idx != Some(pseudo_idx)
            {
                self.blazon_mission_idx = Some(pseudo_idx);
                if !self.accessible_mission_indices.contains(&pseudo_idx) {
                    self.push_accessible_mission(pseudo_idx, profiles);
                }
            }
        }

        let current = self.current_mission_idx.unwrap();

        // Remove the chosen mission from the accessible list
        if current != sherwood_idx {
            self.remove_accessible_mission(current);
        }

        // Log the launched mission
        {
            let cur_name = &self.missions[current].profile(profiles).mission_name;
            let cur_file = &self.missions[current].profile(profiles).mission_filename;
            let blazon_info = match self.blazon_mission_idx {
                Some(bi) => format!(
                    "{} ({})",
                    self.missions[bi].profile(profiles).mission_name,
                    self.missions[bi].profile(profiles).mission_filename,
                ),
                None => "NONE".to_string(),
            };
            tracing::info!(
                "Mission \"{}\" ({}) launched! (blazons: {})",
                cur_name,
                cur_file,
                blazon_info
            );
        }

        current
    }

    // ── mission availability ─────────────────────────────────────────

    /// Whether the campaign currently offers `mission_idx` for selection.
    pub fn is_mission_accessible(&self, mission_idx: usize) -> bool {
        self.accessible_mission_indices.contains(&mission_idx)
    }

    /// Whether [`Self::select_next_mission`] accepts `mission_idx` as a history
    /// replay: it is no longer offered, but a successful record exists.
    pub fn is_mission_replayable(&self, mission_idx: usize) -> bool {
        let mission = self.missions.get(mission_idx).unwrap_or_else(|| {
            panic!(
                "is_mission_replayable: mission index {mission_idx} out of range (campaign has {})",
                self.missions.len()
            )
        });
        mission.attempt_history.has_success() || mission.status == MissionStatus::Won
    }

    // ── select_next_mission ──────────────────────────────────────────

    /// Select a mission from the accessible list as the next to play.
    /// Non-selected missions get their age increased; if they exceed
    /// lifetime, ARES refused state is set.
    ///
    /// Refuses a switch to a different mission while a practice return is
    /// pending; see [`MissionSelectionError`].
    pub fn select_next_mission(
        &mut self,
        mission_idx: Option<usize>,
        profiles: &ProfileManager,
    ) -> Result<(), MissionSelectionError> {
        let target_idx = mission_idx
            .or(self.next_mission_idx)
            .expect("select_next_mission: no mission specified");

        assert!(
            target_idx < self.missions.len(),
            "select_next_mission: mission index {target_idx} out of range"
        );

        // A won Pseudo has no history replay to launch: it was resolved
        // through blazon collection, not played. Refuse that transition
        // before any state change. An unwon accessible Pseudo is the
        // legitimate blazon target the HUD commits in ConvertPeasants
        // mode; selecting it does not launch it (determine_next_mission
        // owns that refusal).
        if self.mission_is_pseudo(target_idx, profiles)
            && self.missions[target_idx].status == MissionStatus::Won
        {
            return Err(MissionSelectionError::PseudoMission {
                requested: target_idx,
            });
        }

        // D19 (#92/#93): a completed mission selected for practice owns a
        // snapshot of the exact pre-selection campaign. Switching to any other
        // mission before the terminal boundary would either strand that
        // snapshot or make `record_mission_attempt` treat the new mission as a
        // history replay of the old one. Refuse before touching any state.
        if self.history_replay_mission_idx.is_some() || self.practice_return_snapshot.is_some() {
            if self.history_replay_mission_idx == Some(target_idx) {
                return Ok(());
            }
            return Err(MissionSelectionError::PracticeReturnPending {
                requested: target_idx,
            });
        }

        if !self.is_mission_accessible(target_idx) {
            // Committing removed this mission from the accessible list. A
            // cancel (`None`) or a re-selection of the still-in-progress
            // committed mission is a no-op: there is no history to replay and
            // the aging/removal side effects only apply to a first commit.
            // Once the mission is completed, an explicit re-selection must
            // flow into the history-replay transition below instead of being
            // silently dropped.
            if self.next_mission_idx == Some(target_idx)
                && (mission_idx.is_none() || !self.is_mission_replayable(target_idx))
            {
                return Ok(());
            }
            assert!(
                self.is_mission_replayable(target_idx),
                "select_next_mission: locked mission {target_idx} is neither accessible nor completed"
            );
            assert_ne!(
                target_idx,
                self.get_sherwood_mission_idx(),
                "select_next_mission: Sherwood cannot be launched as a history replay"
            );
            assert!(
                self.history_replay_mission_idx.is_none()
                    && self.practice_return_snapshot.is_none(),
                "select_next_mission: nested history replay selection is invalid"
            );
            self.practice_return_snapshot = Some(CampaignPracticeReturn::capture(self));
            self.history_replay_mission_idx = Some(target_idx);
            self.next_mission_idx = Some(target_idx);
            self.add_all_to_mission_team();
            return Ok(());
        }

        let indices = self.accessible_mission_indices.clone();
        let mut removal_pos = None;
        for (i, &idx) in indices.iter().enumerate() {
            if idx != target_idx {
                self.missions[idx].increase_age(profiles);

                // NOTE: The original checks the *selected* mission's age
                // against its lifetime, which appears to be a bug — it
                // should likely check the current iteration's mission.
                // We replicate the original behavior exactly.
                let selected_age = self.missions[target_idx].get_age();
                let selected_lifetime = self.missions[target_idx].profile(profiles).life_time;
                if selected_age > selected_lifetime {
                    let ares_refused = self.missions[target_idx]
                        .profile(profiles)
                        .ares_state_refused;
                    self.set_ares_conditional(ares_refused);
                }
            } else {
                removal_pos = Some(i);
            }
        }

        // Store as next mission and remove from accessible list
        self.next_mission_idx = Some(target_idx);
        self.missions[target_idx].reset_age();
        if let Some(pos) = removal_pos {
            self.accessible_mission_indices.remove(pos);
        }
        Ok(())
    }

    // ── force_next_mission ───────────────────────────────────────────

    fn pending_practice_switch_refused(&self, requested: usize) -> bool {
        if (self.history_replay_mission_idx.is_some() || self.practice_return_snapshot.is_some())
            && self.history_replay_mission_idx != Some(requested)
        {
            tracing::warn!(
                requested,
                "refused forced mission selection while a completed-mission practice return is pending"
            );
            return true;
        }
        false
    }

    /// Force a specific mission (by index) as the next mission.
    ///
    /// This authoritative debug/ranked path still refuses to abandon a pending
    /// practice return. It logs the named reason and leaves all state unchanged
    /// rather than creating the ordinary-attempt mismatch that #92/#93 hit.
    /// A won Pseudo is refused the same way, because it cannot be replayed
    /// as a playable mission; an unwon Pseudo may be forced only as the
    /// blazon target, and `determine_next_mission` still refuses to launch it.
    pub fn force_next_mission(&mut self, profiles: &ProfileManager, mission_idx: usize) -> bool {
        if self.pending_practice_switch_refused(mission_idx) {
            return false;
        }
        if self.mission_is_pseudo(mission_idx, profiles)
            && self.missions[mission_idx].status == MissionStatus::Won
        {
            tracing::warn!(
                mission_idx,
                "refused forced selection of a won Pseudo mission as next"
            );
            return false;
        }
        self.next_mission_idx = Some(mission_idx);
        self.add_all_to_mission_team();
        true
    }

    /// Force a mission by filename.
    ///
    /// When `add_forced` is true and no existing mission matches, a new
    /// `MissionProfile` is appended via
    /// [`ProfileManager::add_forced_mission`] and a fresh [`Mission`]
    /// pointing at it is pushed onto `self.missions`. This is the CLI
    /// path for playing an arbitrary `.rhm` that isn't in the campaign
    /// descriptor.
    ///
    /// When `add_forced` is false and the mission isn't found,
    /// `next_mission_idx` is left unchanged.
    /// Returns the mission index that was selected, if any.
    pub fn force_next_mission_by_name(
        &mut self,
        profiles: &mut ProfileManager,
        mission_filename: &str,
        proto_level_filename: &str,
        add_forced: bool,
    ) -> Option<usize> {
        let found = self.missions.iter().enumerate().find_map(|(i, m)| {
            let pi = m.profile_idx?;
            let p = &profiles.missions[pi as usize];
            (p.proto_level_filename
                .eq_ignore_ascii_case(proto_level_filename)
                && p.mission_filename.eq_ignore_ascii_case(mission_filename))
            .then_some(i)
        });

        if let Some(i) = found {
            if self.pending_practice_switch_refused(i) {
                return None;
            }
            return self.force_next_mission(profiles, i).then_some(i);
        }

        if add_forced {
            let i = self.missions.len();
            if self.pending_practice_switch_refused(i) {
                return None;
            }
            // Construct a new Mission from a freshly-allocated profile
            // in the profile manager.  NOTE: callers must hold a
            // `&mut ProfileManager` to mutate the manager — currently
            // zero callers; kept for parity with the CLI flow.
            let profile_idx = profiles.add_forced_mission(
                proto_level_filename.to_string(),
                mission_filename.to_string(),
                mission_filename.to_string(),
            );
            let mut m = Mission::new();
            m.profile_idx = Some(profile_idx);
            m.blazon_price = profiles.missions[profile_idx as usize].blazon_price;
            self.missions.push(m);
            return self.force_next_mission(profiles, i).then_some(i);
        }

        None
    }

    // ── remove_accessible_mission ────────────────────────────────────

    /// Remove a mission from the accessible list and reset its age.
    pub fn remove_accessible_mission(&mut self, mission_idx: usize) {
        if let Some(pos) = self
            .accessible_mission_indices
            .iter()
            .position(|&i| i == mission_idx)
        {
            self.missions[mission_idx].reset_age();
            self.accessible_mission_indices.remove(pos);
        }
    }

    // ── swap_pending_to_accessible_missions ──────────────────────────

    /// Move all pending accessible missions into the main accessible list.
    pub fn swap_pending_to_accessible_missions(&mut self) {
        // Pending entries survive a save too; a won or out-of-range one must
        // not reach the reset loop below.
        self.prune_accessible_missions();
        self.accessible_mission_indices
            .extend_from_slice(&self.pending_accessible_mission_indices);
        // Reset age for all pending missions before clearing
        for &idx in &self.pending_accessible_mission_indices {
            self.missions[idx].reset_age();
        }
        self.pending_accessible_mission_indices.clear();
    }

    // ── clear_accessible_missions ────────────────────────────────────

    /// Reset age of all missions in the accessible list and clear it.
    pub fn clear_accessible_missions(&mut self) {
        for &idx in &self.accessible_mission_indices {
            self.missions[idx].reset_age();
        }
        self.accessible_mission_indices.clear();
    }

    // ── is_mission_team_valid ────────────────────────────────────────

    /// Check that the mission team meets the next mission's requirements
    /// (required characters and required actions).
    pub fn is_mission_team_valid(&self, profiles: &ProfileManager) -> bool {
        let next_idx = self
            .next_mission_idx
            .expect("is_mission_team_valid: no next mission");
        let p = self.missions[next_idx].profile(profiles);

        // A Pseudo blazon event has no playable team requirements to meet.
        if p.mission_type == MissionType::Pseudo {
            return false;
        }

        // Check required characters
        for &char_profile_idx in &p.required_character_indices {
            if !self.find_character(
                CharacterProfileIdx(char_profile_idx),
                &self.mission_team_indices,
            ) {
                return false;
            }
        }

        // Check required actions
        for &action in &p.required_actions {
            if !self.find_action(action, &self.mission_team_indices, profiles) {
                return false;
            }
        }

        true
    }

    // ── get_number_of_peasants_in_gang ───────────────────────────────

    /// Count non-VIP (peasant) characters in the gang.
    pub fn get_number_of_peasants_in_gang(&self, profiles: &ProfileManager) -> usize {
        self.gang_indices
            .iter()
            .filter(|&&gi| {
                if let Some(desc) = self.characters.get(gi)
                    && let Some(cpi) = desc.character_profile_idx
                    && let Some(cp) = profiles.get_character(cpi)
                {
                    return !cp.vip;
                }
                false
            })
            .count()
    }

    // ── get_number_of_peasants_to_convert_to_blazons ─────────────────

    /// How many peasants can be converted to blazons for the next mission.
    /// Returns the number of peasants (not blazons) to convert.
    pub fn get_number_of_peasants_to_convert_to_blazons(&self, profiles: &ProfileManager) -> u16 {
        let next_idx = self
            .next_mission_idx
            .expect("get_number_of_peasants_to_convert_to_blazons: no next mission");
        let p = self.missions[next_idx].profile(profiles);

        if p.peasant_to_blazon_quotation == 0 {
            tracing::error!("Peasant to blazon quotation is zero -- would cause division by zero!");
            return 0;
        }

        // Number of blazons that can be exchanged against the peasants
        let possible_blazons =
            (self.get_size_of_mission_team() as u16) / p.peasant_to_blazon_quotation;

        // Number of blazons still required.  The original computes
        //   `required = blazons_to_win - blazons_to_be_collected
        //               - current_blazons`
        // as naked u16 subtraction — when the player already holds
        // more blazons than the net requirement the value underflows
        // to a huge number, forcing the `possible < required` branch
        // and returning `possible * quotation` ("convert as many
        // peasants as the team allows").  Saturating arithmetic would
        // floor to 0 and silently return 0 ("convert nothing"), which
        // would flip the selected branch.  We reproduce the original
        // wrap by doing the subtractions in signed i32 and treating a
        // negative `required` as "larger than any possible", so the
        // "convert all" branch is selected exactly when the original
        // would.
        let current_blazons = self.get_value(CampaignValue::Blazon);
        let required_signed = (p.number_of_blazons_to_win as i32)
            - (p.number_of_blazons_to_be_collected as i32)
            - current_blazons;
        let possible_signed = possible_blazons as i32;

        // `required_signed < 0` ≡ u16 underflow ≡
        // "required > u16::MAX/2 ≫ possible"; branch selection
        // there always picks `possible`.
        if required_signed < 0 || possible_signed < required_signed {
            possible_blazons * p.peasant_to_blazon_quotation
        } else {
            (required_signed as u16) * p.peasant_to_blazon_quotation
        }
    }

    // ── get_max_number_of_blazons ────────────────────────────────────

    /// Maximum blazons the player is allowed to possess for the current
    /// mission context.
    pub fn get_max_number_of_blazons(&self, profiles: &ProfileManager) -> u16 {
        let current_idx = self.current_mission_idx;

        if let Some(bi) = self
            .blazon_mission_idx
            .filter(|&bi| Some(bi) != current_idx)
        {
            // Preparing a blazon mission: allowed = required - collectable inside
            let p = self.missions[bi].profile(profiles);
            p.number_of_blazons_to_win
                .saturating_sub(p.number_of_blazons_to_be_collected)
        } else if let Some(ci) = current_idx {
            // Inside a blazon mission
            self.missions[ci].profile(profiles).number_of_blazons_to_win
        } else {
            0
        }
    }

    // ── can_convert_merry_men_to_blazons ─────────────────────────────

    /// Can we convert merry men (peasants) into blazons for the given mission?
    pub fn can_convert_merry_men_to_blazons(
        &self,
        mission_idx: usize,
        profiles: &ProfileManager,
    ) -> bool {
        let p = self.missions[mission_idx].profile(profiles);
        let current_blazons = self.get_value(CampaignValue::Blazon);
        let needed =
            (p.number_of_blazons_to_win as i32) - (p.number_of_blazons_to_be_collected as i32);

        current_blazons < needed
            && self.get_number_of_peasants_in_gang(profiles)
                >= p.peasant_to_blazon_quotation as usize
    }

    // ── can_convert_mission_to_blazons ───────────────────────────────

    /// Can the player play another mission to earn blazons for this one?
    pub fn can_convert_mission_to_blazons(
        &self,
        mission_idx: usize,
        profiles: &ProfileManager,
    ) -> bool {
        let p = self.missions[mission_idx].profile(profiles);
        let m = &self.missions[mission_idx];
        let current_blazons = self.get_value(CampaignValue::Blazon);
        let needed =
            (p.number_of_blazons_to_win as i32) - (p.number_of_blazons_to_be_collected as i32);

        !self.pending_accessible_mission_indices.is_empty()
            && (u32::from(m.get_age()) + 1 < u32::from(p.life_time)
                || p.mission_type == MissionType::Pseudo)
            && current_blazons < needed
    }

    // ── can_convert_money_to_blazons ─────────────────────────────────

    /// Can the player buy blazons with money for the given mission?
    pub fn can_convert_money_to_blazons(
        &self,
        mission_idx: usize,
        profiles: &ProfileManager,
    ) -> bool {
        let p = self.missions[mission_idx].profile(profiles);
        let m = &self.missions[mission_idx];
        let current_blazons = self.get_value(CampaignValue::Blazon);
        let ransom = self.get_value(CampaignValue::Ransom);
        let needed =
            (p.number_of_blazons_to_win as i32) - (p.number_of_blazons_to_be_collected as i32);

        (m.get_blazon_price() as i32) <= ransom && current_blazons < needed
    }

    /// Every perk purchase a player can see in the Sherwood perks panel.
    ///
    /// One row per `(campaign character, perk)`, in character table order and
    /// [`Perk::ALL`] order.  `character_names` comes from the host's profile
    /// table (see [`perk_purchase_rows`]); costs come from [`Perk::cost`] and
    /// the current clover balance ([`CampaignValue::Amulets`]) decides whether
    /// a row can be bought and why not.  Ownership is the `PcStatus` bit the
    /// authoritative purchase command reads, so the panel and the command
    /// cannot disagree about what has been bought.
    pub fn perk_purchase_rows(&self, character_names: &[String]) -> Vec<PerkPurchaseRow> {
        perk_purchase_rows(
            &self.characters,
            character_names,
            self.get_value(CampaignValue::Amulets),
        )
    }

    /// The nine-node skill tree rows the Sherwood panel renders.
    ///
    /// Every row's state comes from [`skill_purchase_state`], the same rule
    /// [`Self::purchase_skill`] enforces, so the panel cannot offer a purchase
    /// the campaign would refuse.
    pub fn skill_tree_rows(&self, character_names: &[String]) -> Vec<SkillTreeRow> {
        skill_tree_rows(
            &self.characters,
            character_names,
            self.get_value(CampaignValue::Amulets),
        )
    }

    /// Authoritative tree purchase: check the single rule, charge clovers and
    /// record ownership in both the bitmask and the legacy perk flags.
    ///
    /// Returns the exact [`SkillPurchaseState`] that refused the purchase, or
    /// `Ok(())`.  No caller may pre-check affordability and skip this check.
    pub fn purchase_skill(
        &mut self,
        character_idx: u16,
        node: SkillNode,
    ) -> Result<(), SkillPurchaseState> {
        let index = usize::from(character_idx);
        let Some(character) = self.characters.get(index) else {
            tracing::warn!(
                character_idx,
                character_count = self.characters.len(),
                ?node,
                "skill purchase rejected: campaign has no such character"
            );
            return Err(SkillPurchaseState::Unaffordable);
        };
        let state =
            skill_purchase_state(node, self.get_value(CampaignValue::Amulets), |candidate| {
                character.has_skill(candidate)
            });
        if !state.purchasable() {
            return Err(state);
        }
        self.characters[index].grant_skill(node);
        self.subtract_value(CampaignValue::Amulets, node.cost());
        debug_assert!(
            self.get_value(CampaignValue::Amulets) <= MAXIMUM_AMULETS_NUMBER,
            "a purchase cannot raise the clover purse above its cap"
        );
        Ok(())
    }

    // ── find_character ───────────────────────────────────────────────

    /// Check if a character (by profile index) is present in a team.
    pub fn find_character(
        &self,
        character_profile_idx: CharacterProfileIdx,
        team: &[usize],
    ) -> bool {
        team.iter().any(|&ti| {
            self.characters
                .get(ti)
                .and_then(|c| c.character_profile_idx)
                == Some(character_profile_idx)
        })
    }

    // ── find_action ──────────────────────────────────────────────────

    /// Check if any character in the team has the specified action.
    /// Accepts contextual actions and the directional substitutions used by
    /// mission requirements.
    pub fn find_action(
        &self,
        action: crate::profiles::Action,
        team: &[usize],
        profiles: &ProfileManager,
    ) -> bool {
        for &ti in team {
            let desc = match self.characters.get(ti) {
                Some(d) => d,
                None => continue,
            };
            let cpi = match desc.character_profile_idx {
                Some(i) => i,
                None => continue,
            };
            let cp = match profiles.get_character(cpi) {
                Some(p) => p,
                None => continue,
            };

            if character_satisfies_mission_action(cp, action) {
                return true;
            }
        }

        false
    }

    // ── log_report ───────────────────────────────────────────────────

    /// Log campaign state using tracing::info!
    pub fn log_report(&self, profiles: &ProfileManager) {
        tracing::info!("---------- Campaign ----------");
        tracing::info!("  Ransom: {}", self.get_value(CampaignValue::Ransom));
        tracing::info!("  Gang size: {}", self.get_size_of_gang());
        tracing::info!("  ARES: {}", self.get_ares());

        tracing::info!("---------- Missions ----------");
        for (i, m) in self.missions.iter().enumerate() {
            let p = m.profile(profiles);
            let state = match m.status {
                MissionStatus::Won => "WON",
                MissionStatus::Lost => "LOST",
                MissionStatus::Available => "AVAILABLE",
            };
            let (accessible, reason) = match m.is_accessible_why(self, profiles) {
                Ok(()) => ("ACCESSIBLE", ""),
                Err(why) => ("NOT ACCESSIBLE", why),
            };
            tracing::info!(
                "  Mission[{}] \"{}\" ({},{}): {} - {} ({})",
                i,
                p.mission_name,
                p.mission_filename,
                p.proto_level_filename,
                state,
                accessible,
                reason
            );
        }

        tracing::info!("---------- Robin's gang ----------");
        for (i, &gi) in self.gang_indices.iter().enumerate() {
            if let Some(desc) = self.characters.get(gi) {
                let profile_name = desc
                    .character_profile_idx
                    .and_then(|cpi| profiles.get_character(cpi))
                    .map(|cp| cp.profile_name.as_str())
                    .unwrap_or("unknown");
                // This is a developer trace; we deliberately log the raw
                // `name` rather than `display_name(menu_text)` since the
                // campaign struct doesn't carry a `MenuTextLookup` and
                // plumbing one through purely for a debug print isn't
                // worth the surgery.  A `name_override` from PROP_NAME
                // will show as the underlying `name` / empty string
                // here — debriefing/render paths still resolve
                // correctly.
                tracing::info!(
                    "  Gang member[{}]: \"{}\" ({})",
                    i,
                    desc.status.name,
                    profile_name
                );
            }
        }
    }

    // ── reset ────────────────────────────────────────────────────────

    /// Reset the campaign to its initial state, recreating missions and
    /// gang from the loaded profiles.
    pub fn reset(&mut self, profiles: &ProfileManager, difficulty: DifficultyLevel) {
        self.last_mission_idx = None;
        self.current_mission_idx = None;
        self.next_mission_idx = None;
        self.blazon_mission_idx = None;
        self.ares = -1;
        self.last_pseudo_mission_status = MissionStatus::Available;
        self.pre_mission_snapshot = None;
        self.pre_mission_rng_seed = None;
        self.pre_mission_sim_config = None;
        self.pre_mission_was_preselected = false;
        self.mission_attempt_sequence = 0;
        self.campaign_history_run_id = None;
        self.history_replay_mission_idx = None;
        self.practice_return_snapshot = None;

        // Reset values, set initial ransom
        self.values = enum_map! { _ => 0 }.into();
        self.values[CampaignValue::Ransom] = INITIAL_RANSOM;
        self.deeds = Default::default();

        // Recreate missions and gang from profiles

        self.missions.clear();
        for (i, mp) in profiles.missions.iter().enumerate() {
            let mut m = Mission::new();
            m.profile_idx = Some(i as u32);
            m.blazon_price = mp.blazon_price;
            self.missions.push(m);
        }

        self.characters.clear();
        self.gang_indices.clear();
        self.reservist_indices.clear();
        // Each character-pool entry is initialised with full pockets —
        // ammo is seeded from the profile's max-ammo values, then
        // difficulty-scaled. Only forest Robin is put into the initial
        // gang below, matching original-game gang creation.
        let mut robin_char_idx: Option<usize> = None;
        for (i, cp) in profiles.characters.iter().enumerate() {
            self.characters.push(PcDescription {
                character_profile_idx: Some(CharacterProfileIdx(i as u32)),
                instanced: false,
                status: PcStatus::from_profile(cp, true, difficulty),
                skills: Default::default(),
            });
            if robin_char_idx.is_none() && cp.profile_name == "Robin des bois" {
                robin_char_idx = Some(i);
            }
        }

        assert!(
            profiles.characters.len() > 1,
            "campaign reset: need at least two character profiles (Robin Town + Robin Hood)"
        );
        self.seed_initial_gang(robin_char_idx.unwrap_or(1));
        self.mission_team_indices.clear();
        self.mission_team_indices
            .extend_from_slice(&self.gang_indices);

        // Recreate the per-type production sector slots.
        self.production_sectors = default_production_sectors();

        self.accessible_mission_indices.clear();
        self.pending_accessible_mission_indices.clear();
        self.reservist_indices.clear();
        self.collected_relics.clear();
        self.peasant_names.clear();
    }

    /// Rebuild the gang from a PC specification string (e.g. "RJMT").
    /// Used when the gang-string global option is set.
    /// Each character in the string maps to a profile name:
    ///   R=Robin, J=Petit Jean, T=Frere Tuck, S=Stutely,
    ///   W=Will Ecarlate, M=Lady Marianne, A/B/C=Paysan A/B/C,
    ///   F=Ferris.
    pub fn create_gang_from_pcs(
        &mut self,
        pcs: &str,
        profiles: &ProfileManager,
        difficulty: DifficultyLevel,
    ) {
        self.create_gang_from_pcs_with_file_exists(pcs, profiles, difficulty, |path| {
            crate::sbfile::global_file_system()
                .try_exists(path)
                .unwrap_or_else(|error| {
                    panic!("cannot inspect campaign resource {path:?}: {error:?}")
                })
        });
    }

    pub fn create_gang_from_pcs_with_file_exists(
        &mut self,
        pcs: &str,
        profiles: &ProfileManager,
        difficulty: DifficultyLevel,
        mut file_exists: impl FnMut(&str) -> bool,
    ) {
        let char_names: Vec<&str> = pcs
            .chars()
            .filter_map(|c| match c.to_ascii_uppercase() {
                'R' => Some("Robin des bois"),
                'J' => Some("Petit Jean"),
                'T' => Some("Frere Tuck"),
                'S' => Some("Stutely"),
                'W' => Some("Will Ecarlate"),
                'M' => Some("Lady Marianne"),
                'A' => Some("Paysan A"),
                'B' => Some("Paysan B"),
                'C' => Some("Paysan C"),
                'F' => Some("Ferris"),
                _ => {
                    tracing::error!("Unknown PC code '{c}' in gang string");
                    None
                }
            })
            .collect();

        self.gang_indices.clear();
        self.characters.clear();

        // Each named gang member is initialised with full pockets;
        // ammo is difficulty-scaled.
        for name in &char_names {
            // Find the character profile index by name (case-sensitive).
            // If multiple profiles share the same name (e.g. forest/town Robin),
            // prefer the one whose RHS file actually exists on disk.
            let candidates: Vec<(usize, &crate::profiles::CharacterProfile)> = profiles
                .characters
                .iter()
                .enumerate()
                .filter(|(_, cp)| cp.profile_name == *name)
                .collect();
            let found = candidates
                .iter()
                .find(|(_, cp)| {
                    let path = format!("Data/Characters/{}.rhs", cp.filename);
                    file_exists(&path)
                })
                .or_else(|| candidates.first())
                .map(|&(idx, cp)| (idx, cp));
            if let Some((idx, cp)) = found {
                self.characters.push(PcDescription {
                    character_profile_idx: Some(CharacterProfileIdx(idx as u32)),
                    instanced: false,
                    status: PcStatus::from_profile(cp, true, difficulty),
                    skills: Default::default(),
                });
                self.gang_indices.push(self.characters.len() - 1);
            } else {
                tracing::error!("Character profile '{}' not found for PC code", name);
            }
        }

        tracing::info!(
            "Created gang from PCs '{}': {} members",
            pcs,
            self.gang_indices.len()
        );
    }

    // ═══════════════════════════════════════════════════════════════
    // Mission selection algorithm
    // ═══════════════════════════════════════════════════════════════

    /// Determine which missions are accessible and select candidates.
    pub fn determine_accessible_missions(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        profiles: &ProfileManager,
    ) {
        // A restored save can carry pool entries that are stale: a mission won
        // since the pools were written, or an index the catalogue no longer
        // has. Prune before anything reads them.
        self.prune_accessible_missions();
        self.collect_accessible_missions(profiles, false);

        // An empty purse must never strand the campaign. When nothing at all
        // is affordable, retry with the minimum ransom waived so the next
        // story mission stays reachable; story state, prerequisites, gang
        // size and the maximum ransom still gate the retry.
        if self.accessible_mission_indices.is_empty()
            && !self.is_complete(profiles)
            && self.collect_accessible_missions(profiles, true)
        {
            tracing::warn!(
                "Campaign: no affordable mission; waiving the minimum ransom for the next one"
            );
        }

        self.select_missions(sim, false, profiles);
        self.select_missions(sim, true, profiles);
    }

    /// Whether `mission_idx` may be offered at all: it exists in the catalogue
    /// and has not already been won. A won mission is progress, not a
    /// candidate; an out-of-range index can only come from a stale save.
    fn mission_can_be_offered(&self, mission_idx: usize) -> bool {
        self.missions
            .get(mission_idx)
            .is_some_and(|mission| mission.status != MissionStatus::Won)
    }

    /// Drop stale entries from both accessible pools.
    fn prune_accessible_missions(&mut self) {
        let accessible = std::mem::take(&mut self.accessible_mission_indices);
        self.accessible_mission_indices = accessible
            .into_iter()
            .filter(|&idx| self.mission_can_be_offered(idx))
            .collect();
        let pending = std::mem::take(&mut self.pending_accessible_mission_indices);
        self.pending_accessible_mission_indices = pending
            .into_iter()
            .filter(|&idx| self.mission_can_be_offered(idx))
            .collect();
    }

    /// Append missions that may be offered right now, returning whether the
    /// waiver pass added one.
    ///
    /// `allow_unaffordable` accepts a mission whose only unmet condition is
    /// its minimum ransom. It exists for the last-resort pass in
    /// [`Self::determine_accessible_missions`]; every other gate is checked
    /// in full, so a mission that is also blocked by story state, a
    /// prerequisite, the gang size or its maximum ransom is still refused.
    /// The waiver offers a single mission (obligatory first, then map
    /// priority, then catalogue order) so it cannot widen the pool into a
    /// state the obligation filter treats as impossible data.
    fn collect_accessible_missions(
        &mut self,
        profiles: &ProfileManager,
        allow_unaffordable: bool,
    ) -> bool {
        let mut waived: Option<usize> = None;
        // First mission is always Sherwood -- skip it (index 0)
        for i in 1..self.missions.len() {
            // A won mission is campaign progress, not a candidate: re-offering
            // it here would also reset its status to Available below, losing
            // the win and looping the campaign on the same missions forever.
            // A completed mission is still reachable as a history replay.
            if self.missions[i].status == MissionStatus::Won {
                continue;
            }
            if self.accessible_mission_indices.contains(&i) {
                continue;
            }
            let eligible = {
                let mut failures = self.missions[i].eligibility_failures(self, profiles);
                if allow_unaffordable {
                    failures.all(|failure| {
                        matches!(failure, MissionEligibilityFailure::MinimumRansom { .. })
                    })
                } else {
                    failures.next().is_none()
                }
            };
            if !eligible {
                continue;
            }

            if allow_unaffordable {
                // The waiver prefers a playable mission. A Pseudo is a
                // blazon event, never something the player can be sent
                // to play, so it is only the last resort when no playable
                // mission is affordable; rank it after every real mission.
                let candidate = self.missions[i].profile(profiles);
                let better = match waived {
                    Some(best) => {
                        let best_profile = self.missions[best].profile(profiles);
                        (
                            self.mission_is_pseudo(i, profiles),
                            !candidate.obligatory,
                            candidate.priority,
                            i,
                        ) < (
                            self.mission_is_pseudo(best, profiles),
                            !best_profile.obligatory,
                            best_profile.priority,
                            best,
                        )
                    }
                    None => true,
                };
                if better {
                    waived = Some(i);
                }
                continue;
            }

            self.push_accessible_mission(i, profiles);
        }

        let Some(i) = waived else {
            return false;
        };
        self.push_accessible_mission(i, profiles);
        true
    }

    fn push_accessible_mission(&mut self, mission_idx: usize, profiles: &ProfileManager) {
        self.accessible_mission_indices.push(mission_idx);
        self.missions[mission_idx].status = MissionStatus::Available;

        if let Some(idx) = self.missions[mission_idx].profile_idx
            && let Some(p) = profiles.missions.get(idx as usize)
        {
            tracing::info!(
                "New accessible mission: {} ({})",
                p.mission_name,
                p.mission_filename
            );
        }
    }

    /// Run the multi-pass mission selection pipeline.
    fn select_missions(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        pending: bool,
        profiles: &ProfileManager,
    ) {
        let mut attempts_left = 10u32;

        while attempts_left > 0 {
            let mut candidates: Vec<usize> = if pending {
                if self.pending_accessible_mission_indices.is_empty() {
                    return;
                }
                self.pending_accessible_mission_indices.clone()
            } else {
                self.accessible_mission_indices.clone()
            };

            if candidates.len() > 1 {
                self.filter_by_age(&mut candidates, profiles);
            }
            if candidates.len() > 1 {
                self.filter_by_obligation(&mut candidates, profiles);
            }

            if !pending {
                if candidates.len() > 1 {
                    self.filter_blazon_by_chance(sim, &mut candidates, profiles);
                }
                self.filter_by_blazons(&mut candidates, profiles);
            }

            if candidates.len() > 1 {
                self.filter_by_repetition(&mut candidates);
            }
            if candidates.len() > 1 {
                self.filter_non_blazon_by_chance(sim, &mut candidates, profiles);
            }
            if candidates.len() > 1 {
                self.filter_by_location(&mut candidates, profiles);
            }

            if !candidates.is_empty() {
                if pending {
                    self.pending_accessible_mission_indices = candidates;
                } else {
                    self.accessible_mission_indices = candidates;
                }
                return;
            }

            attempts_left -= 1;
        }

        // Failed after 10 attempts -- force a random pick.
        //
        // Re-seed fallback from the current accessible/pending list
        // and, for the non-pending path, run the blazon filter on it
        // so the random pick can't land on a mission whose blazon
        // requirement isn't satisfied.
        let mut fallback: Vec<usize> = if pending {
            self.pending_accessible_mission_indices.clone()
        } else {
            self.accessible_mission_indices.clone()
        };
        if !pending {
            self.filter_by_blazons(&mut fallback, profiles);
            // A pool made only of blazon producers has nobody to serve, so
            // the filter drops all of it. Discarding the last mission would
            // leave the HQ with nothing to offer; keep the unfiltered pool
            // instead and let the mission play.
            if fallback.is_empty() {
                fallback = self.accessible_mission_indices.clone();
            }
        }

        if fallback.is_empty() {
            tracing::warn!("Campaign: no accessible mission to select");
            return;
        }

        tracing::warn!("Campaign: unable to determine accessible mission, forcing");

        if fallback.len() > 1 {
            let pick = fallback[crate::sim_rng::usize(
                sim,
                crate::sim_rng::RngSite::CampaignForcedMission,
                0..fallback.len(),
            )];
            if pending {
                self.pending_accessible_mission_indices = vec![pick];
            } else {
                // Reset age on every non-picked accessible mission so
                // their age-based filters restart cleanly next tick.
                let others: Vec<usize> = self.accessible_mission_indices.clone();
                for idx in others {
                    if idx != pick {
                        self.missions[idx].reset_age();
                    }
                }
                self.accessible_mission_indices = vec![pick];
            }
            return;
        }

        // Even when the forced pick degrades to size ≤ 1, always
        // write the (possibly-empty or single-element) fallback back
        // to the accessible / pending list.
        if pending {
            self.pending_accessible_mission_indices = fallback;
        } else {
            self.accessible_mission_indices = fallback;
        }
    }

    /// Remove missions that have exceeded their lifetime.
    /// Historical missions at lifetime-1 become the only option.
    fn filter_by_age(&mut self, candidates: &mut Vec<usize>, profiles: &ProfileManager) {
        // Check for historical mission at last chance.
        // The original uses `age == life_time - 1` on unsigned 16-bit
        // values, which underflows to u16::MAX when `life_time == 0`
        // — meaning the predicate essentially never fires for a
        // 0-lifetime profile. `saturating_sub` would incorrectly fire
        // on `age == 0` for `life_time == 0`, so guard on
        // `life_time > 0` to preserve the original behaviour.
        for &idx in candidates.iter() {
            let m = &self.missions[idx];
            let p = m.profile(profiles);
            if p.mission_type == MissionType::Historical
                && p.life_time > 0
                && m.age == p.life_time - 1
            {
                tracing::info!("Last chance for historical mission: {}", p.mission_name);
                for &other in candidates.iter() {
                    if other != idx {
                        self.missions[other].age = 0;
                    }
                }
                *candidates = vec![idx];
                return;
            }
        }

        // Collect expired indices so we can mutate both `candidates` and
        // `self.missions` (via `set_mission_done`) without aliasing.
        let expired: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&idx| {
                let m = &self.missions[idx];
                m.age >= m.profile(profiles).life_time
            })
            .collect();

        for idx in expired {
            let (should_set_done, mission_name) = {
                let m = &self.missions[idx];
                let p = m.profile(profiles);
                let should = !m.is_done()
                    && matches!(p.mission_type, MissionType::Pseudo | MissionType::Attack);
                (should, p.mission_name.clone())
            };
            tracing::info!("Mission expired (age): {}", mission_name);
            // Reset age on the expired mission before removing it from
            // candidates: the mission still lives in `self.missions`
            // and could be re-added later via
            // `determine_accessible_missions`, so clearing the
            // accrued age keeps future eligibility correct.
            self.missions[idx].reset_age();
            candidates.retain(|&i| i != idx);
            // Expired PSEUDO/ATTACK missions that weren't done get
            // marked lost — advances ARES to the lost state and wipes
            // the blazon value if this was the blazon mission.
            if should_set_done {
                self.set_mission_done(false, Some(idx), profiles);
            }
        }
    }

    /// Keep only obligatory mission if one exists.
    fn filter_by_obligation(&mut self, candidates: &mut Vec<usize>, profiles: &ProfileManager) {
        // Sort by obligation first.  Sorting doesn't change the
        // keep-set in the single-obligatory case, but it matters if
        // two obligatory entries exist because the diagnostic message
        // names `missions[0]` / `missions[1]` of the sorted list.
        candidates
            .sort_by(|&a, &b| self.missions[a].cmp_by_obligation(&self.missions[b], profiles));

        if candidates.len() < 2 {
            return;
        }
        let first = candidates[0];
        let second = candidates[1];
        if !self.missions[first].profile(profiles).obligatory {
            return;
        }

        // Two obligatory missions coexisting is a profile-data bug;
        // respect the no-fake-data rule and panic rather than
        // silently picking one.
        if self.missions[second].profile(profiles).obligatory {
            panic!(
                "Campaign: more than one obligatory mission encountered ({} and {})",
                self.missions[first].profile(profiles).mission_name,
                self.missions[second].profile(profiles).mission_name,
            );
        }

        // Reset age on every non-obligatory mission before dropping it.
        for &idx in candidates.iter().skip(1) {
            tracing::info!(
                "Mission removed (obligatory): {}",
                self.missions[idx].profile(profiles).mission_name
            );
            self.missions[idx].reset_age();
        }
        candidates.truncate(1);
    }

    /// Random chance filter for blazon (attack/pseudo) missions.
    fn filter_blazon_by_chance(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        candidates: &mut Vec<usize>,
        profiles: &ProfileManager,
    ) {
        let backup = candidates.clone();
        candidates.retain(|&idx| {
            let m = &self.missions[idx];
            let p = m.profile(profiles);
            // Don't filter non-blazon missions or already-accessible ones
            if !m.requires_blazons(profiles) || m.age != 0 {
                return true;
            }
            let chance =
                crate::sim_rng::usize(sim, crate::sim_rng::RngSite::CampaignAccessChance, 0..101);
            if p.access_probability < chance as u16 {
                self.missions[idx].age = 0;
                false
            } else {
                true
            }
        });
        if candidates.is_empty() {
            *candidates = backup;
        }
    }

    /// Random chance filter for non-blazon missions.
    fn filter_non_blazon_by_chance(
        &mut self,
        sim: &crate::sim_rng::SimulationContext,
        candidates: &mut Vec<usize>,
        profiles: &ProfileManager,
    ) {
        let backup = candidates.clone();
        candidates.retain(|&idx| {
            let m = &self.missions[idx];
            let p = m.profile(profiles);
            if m.requires_blazons(profiles) || m.age != 0 {
                return true;
            }
            let chance =
                crate::sim_rng::usize(sim, crate::sim_rng::RngSite::CampaignAccessChance, 0..101);
            if p.access_probability < chance as u16 {
                self.missions[idx].age = 0;
                false
            } else {
                true
            }
        });
        if candidates.is_empty() {
            *candidates = backup;
        }
    }

    /// Remove recently played missions to avoid repetition.
    fn filter_by_repetition(&mut self, candidates: &mut Vec<usize>) {
        for last_idx in self.recent_campaign_mission_indices().into_iter().rev() {
            if candidates.len() <= 1 {
                break;
            }
            if let Some(pos) = candidates.iter().position(|&c| c == last_idx) {
                self.missions[last_idx].age = 0;
                candidates.remove(pos);
            }
        }
    }

    /// The Original game serialized a separate three-entry launch list. A
    /// native campaign derives the same selection input from canonical
    /// campaign attempts, avoiding a second compatibility/history lane.
    fn recent_campaign_mission_indices(&self) -> Vec<usize> {
        let mut played: Vec<(u64, usize)> = self
            .missions
            .iter()
            .enumerate()
            .flat_map(|(mission_index, mission)| {
                mission
                    .attempt_history()
                    .attempts()
                    .iter()
                    .filter(|attempt| attempt.kind() == MissionAttemptKind::Campaign)
                    .map(move |attempt| (attempt.sequence(), mission_index))
            })
            .collect();
        played.sort_unstable_by_key(|&(sequence, _)| sequence);
        let keep_from = played.len().saturating_sub(3);
        played
            .into_iter()
            .skip(keep_from)
            .map(|(_, mission_index)| mission_index)
            .collect()
    }

    /// For same-location missions, keep highest priority only.
    fn filter_by_location(&mut self, candidates: &mut Vec<usize>, profiles: &ProfileManager) {
        // Sort by location then priority
        candidates.sort_by(|&a, &b| {
            self.missions[a].cmp_by_location_and_priority(&self.missions[b], profiles)
        });

        let mut last_location: Option<u32> = None;
        let mut last_priority: u16 = 0xFFFF;
        let mut to_remove = Vec::new();

        for (i, &idx) in candidates.iter().enumerate() {
            let p = self.missions[idx].profile(profiles);
            let loc = p.location as u32;
            if last_location == Some(loc) {
                // Two candidates sharing both location and priority
                // is malformed profile data — panic rather than
                // silently dropping one.
                if p.priority == last_priority {
                    panic!(
                        "Campaign: two candidate missions share location and priority ({})",
                        p.mission_name,
                    );
                }
                // Same location as previous -- lower priority, remove
                to_remove.push(i);
            } else {
                last_location = Some(loc);
                last_priority = p.priority;
            }
        }

        for i in to_remove.into_iter().rev() {
            let idx = candidates[i];
            tracing::info!(
                "Mission removed (location): {}",
                self.missions[idx].profile(profiles).mission_name
            );
            // Reset age before erase — a dropped location loser keeps
            // accessibility for a future tick instead of aging out.
            self.missions[idx].reset_age();
            candidates.remove(i);
        }
    }

    /// Blazon mission selection -- at most one blazon mission at a time,
    /// others moved to pending.
    fn filter_by_blazons(&mut self, candidates: &mut Vec<usize>, profiles: &ProfileManager) {
        // The size==1 and size==0 arms still update
        // `blazon_mission_idx` — to the singleton if it requires
        // blazons, to None otherwise. We must keep it in sync on
        // every select_missions pass, otherwise callers
        // (consume_blazons_post_mission, can_convert_*) read a stale
        // value from the previous tick.
        if candidates.len() < 2 {
            self.blazon_mission_idx = match candidates.first() {
                Some(&idx) if self.missions[idx].requires_blazons(profiles) => Some(idx),
                _ => None,
            };
            return;
        }

        // Find first mission requiring blazons
        let blazon_idx = candidates
            .iter()
            .find(|&&idx| self.missions[idx].requires_blazons(profiles))
            .copied();
        self.blazon_mission_idx = blazon_idx;

        self.pending_accessible_mission_indices.clear();

        let mut keep = Vec::new();
        for &idx in candidates.iter() {
            let m = &self.missions[idx];
            if m.requires_blazons(profiles) && Some(idx) != blazon_idx {
                // Extra blazon mission -- remove
                self.missions[idx].age = 0;
            } else if m.produces_blazons(profiles) {
                if blazon_idx.is_none() {
                    // Produces blazons but nobody needs them -- remove
                    self.missions[idx].age = 0;
                } else if Some(idx) == blazon_idx {
                    keep.push(idx);
                } else {
                    // Move to pending
                    self.pending_accessible_mission_indices.push(idx);
                }
            } else {
                keep.push(idx);
            }
        }
        *candidates = keep;
    }

    /// Resolve whether the sector has its named specialist among occupants.
    /// Lives here because specialist name resolution needs the
    /// Campaign-owned `PcDescription` → `CharacterProfile` lookup.
    pub fn sector_has_specialist(
        &self,
        sector: &crate::sector_production::SectorProduction,
        profiles: &ProfileManager,
    ) -> bool {
        let expected = match crate::sherwood_stat::specialist_name_for_type(sector.prod_type) {
            Some(n) => n,
            None => return false,
        };
        for occ in &sector.occupants {
            let Some(desc) = self.characters.get(occ.pc_description_idx) else {
                // "No fake data": occupants recorded on a sector must point
                // to live PcDescriptions — a missing one means the save is
                // inconsistent.
                panic!(
                    "production sector occupant index {} out of range (campaign has {} characters)",
                    occ.pc_description_idx,
                    self.characters.len()
                );
            };
            let Some(profile_idx) = desc.character_profile_idx else {
                continue;
            };
            let Some(profile) = profiles.get_character(profile_idx) else {
                continue;
            };
            // Case-insensitive comparison against the profile name.
            if profile.profile_name.eq_ignore_ascii_case(expected) {
                return true;
            }
        }
        false
    }
}

// ─── Construction ────────────────────────────────────────────────

impl Campaign {
    /// Create a campaign from profiles loaded from disk.
    pub fn create(profiles: &ProfileManager, difficulty: DifficultyLevel) -> Campaign {
        let campaign = Campaign::from_profiles(profiles, difficulty);
        tracing::info!(
            "Rust campaign: {} missions, {} characters, {} in gang",
            campaign.missions.len(),
            campaign.characters.len(),
            campaign.gang_indices.len()
        );
        campaign
    }
}

// ─── Tests ───────────────────────────────────────────────────────

/// A team member can satisfy a mission ability through a direct or contextual
/// action. Substitutions are directional: a stronger hit satisfies Hit, but a
/// normal hit does not satisfy HitHard.
pub fn character_satisfies_mission_action(
    profile: &crate::profiles::CharacterProfile,
    action: crate::profiles::Action,
) -> bool {
    use crate::profiles::Action;
    profile.has_action(action)
        || profile.has_contextual_action(action)
        || match action {
            Action::Hit => profile.has_action(Action::HitHard),
            Action::Eat => profile.has_action(Action::Guzzle),
            Action::LittleJohnCarry => profile.has_contextual_action(Action::FarmerCarry),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn achievement_results(
        id: AchievementId,
        evaluation: crate::achievement::AchievementEvaluation,
    ) -> MissionAchievementResults {
        achievement_results_for([(id, evaluation)])
    }

    fn achievement_results_for(
        evaluations: impl IntoIterator<
            Item = (AchievementId, crate::achievement::AchievementEvaluation),
        >,
    ) -> MissionAchievementResults {
        let mut state = crate::achievement::MissionAchievementState::from_mission_start();
        for (id, evaluation) in evaluations {
            state.record_evaluation(id, evaluation).unwrap();
        }
        *state.finalize_success()
    }

    fn record_and_attest_achievement_attempt(
        campaign: &mut Campaign,
        mission_index: usize,
        results: MissionAchievementResults,
        context: AchievementRunContext,
        profiles: &ProfileManager,
    ) -> AchievementHistoryUpdate {
        campaign.current_mission_idx = Some(mission_index);
        campaign.record_mission_attempt(
            mission_index,
            MissionAttemptOutcome::Won,
            Some(100),
            Some(0xcafe),
            60,
            crate::engine::SimConfig::default(),
            &crate::mission_stat::MissionStat::default(),
            Some(results),
        );
        campaign
            .attest_mission_achievement_attempt(
                campaign.latest_mission_attempt_key().unwrap(),
                AchievementUnlockPolicy::default(),
                context,
                profiles,
            )
            .unwrap()
    }

    fn achievement_test_profiles() -> ProfileManager {
        let mut profiles = ProfileManager::new();
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            mission_type: MissionType::Hq,
            ..Default::default()
        });
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 0x3141,
            mission_name: "Field One".into(),
            mission_type: MissionType::Historical,
            ..Default::default()
        });
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 0x4948,
            mission_name: "H12".into(),
            mission_type: MissionType::Historical,
            ..Default::default()
        });
        profiles
    }

    fn achievement_test_campaign(profiles: &ProfileManager) -> Campaign {
        Campaign {
            missions: profiles
                .missions
                .iter()
                .enumerate()
                .map(|(index, _)| Mission {
                    profile_idx: Some(index as u32),
                    ..Mission::new()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn suggested_choice_uses_committed_index() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1, 2];
        campaign.next_mission_idx = Some(2);

        // A Sherwood commit is authoritative: it wins over other offered
        // missions and over the map's ranking of the remaining options.
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    #[test]
    fn suggested_choice_uses_game_rank_for_sherwood_options() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);

        // Two offered missions share the same availability rank; the campaign
        // map breaks the tie by catalogue order, not by list order.
        campaign.accessible_mission_indices = vec![2, 1];
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(1));

        // A completed mission is replayable but not offered. It ranks below
        // the offered mission and is never the suggested next mission, even
        // at a lower catalogue index.
        campaign.missions[1].status = MissionStatus::Won;
        campaign.accessible_mission_indices = vec![2];
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    #[test]
    fn a_won_mission_is_not_reoffered_as_accessible() {
        // The prologue is genuinely eligible otherwise (unlike the achievement
        // fixture's default profile, which is expired and above its maximum
        // ransom before the win check even runs).
        let profiles = progression_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[1].status = MissionStatus::Won;
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        // Re-adding a completed mission also reset its status to Available,
        // which lost the win and looped the campaign on the same mission.
        assert!(!campaign.accessible_mission_indices.contains(&1));
        assert_eq!(campaign.missions[1].status, MissionStatus::Won);
        assert_ne!(campaign.suggested_next_mission(&profiles), Some(1));
    }

    /// A three-mission chain plus two deliberately locked siblings:
    /// `[0]` is the HQ, `[1]` is a won prologue, `[2]` needs the prologue and
    /// more ransom than the purse holds, `[3]` is unaffordable *and* above its
    /// maximum ransom, `[4]` is unaffordable and needs an unwon mission.
    fn progression_test_profiles() -> ProfileManager {
        let mut profiles = ProfileManager::new();
        let mission = |id: u32,
                       name: &str,
                       location: crate::profiles::MissionLocation,
                       priority: u16,
                       min_ransom: u32,
                       max_ransom: u32,
                       required: Vec<u32>| crate::profiles::MissionProfile {
            id,
            mission_name: name.into(),
            mission_type: MissionType::Historical,
            location,
            priority,
            min_ransom,
            max_ransom,
            max_gang_size: 10_000,
            life_time: 10,
            access_probability: 100,
            missions_required_to_be_done: required,
            ..Default::default()
        };
        use crate::profiles::MissionLocation;
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            mission_type: MissionType::Hq,
            ..Default::default()
        });
        profiles.missions.push(mission(
            2,
            "Prologue",
            MissionLocation::Sherwood,
            1,
            0,
            200_000,
            vec![],
        ));
        profiles.missions.push(mission(
            3,
            "Next",
            MissionLocation::Nottingham,
            2,
            5_000,
            200_000,
            vec![2],
        ));
        profiles.missions.push(mission(
            4,
            "Too Rich",
            MissionLocation::Lincoln,
            3,
            5_000,
            0,
            vec![],
        ));
        profiles.missions.push(mission(
            5,
            "Needs Unwon",
            MissionLocation::York,
            4,
            5_000,
            200_000,
            vec![4],
        ));
        profiles
    }

    #[test]
    fn a_won_mission_never_strands_the_campaign_on_an_empty_purse() {
        let profiles = progression_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[1].status = MissionStatus::Won;
        campaign.set_value(CampaignValue::Ransom, 100);
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        // The only remaining candidate costs more than the purse holds. A
        // campaign that can never afford it would launch the HQ with nothing
        // to choose and strand the player, so the minimum ransom is the one
        // gate the selection may waive when the pool would otherwise be empty.
        assert!(
            campaign.accessible_mission_indices.contains(&2),
            "the next story mission must stay reachable: {:?}",
            campaign.accessible_mission_indices
        );
        // Every other gate still holds: an over-budget mission and one whose
        // prerequisite is not won stay out.
        assert!(!campaign.accessible_mission_indices.contains(&3));
        assert!(!campaign.accessible_mission_indices.contains(&4));
    }

    #[test]
    fn the_ransom_fallback_does_not_reopen_a_won_mission() {
        let profiles = progression_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[1].status = MissionStatus::Won;
        campaign.missions[2].status = MissionStatus::Won;
        campaign.set_value(CampaignValue::Ransom, 100);
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        assert!(!campaign.accessible_mission_indices.contains(&1));
        assert_eq!(campaign.missions[1].status, MissionStatus::Won);
        assert_eq!(campaign.missions[2].status, MissionStatus::Won);
    }

    #[test]
    fn a_save_restored_pool_drops_a_won_mission() {
        let profiles = progression_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[1].status = MissionStatus::Won;
        // A save restores the pools as they were: a mission won since they
        // were written is still listed there.
        campaign.accessible_mission_indices = vec![1];
        campaign.pending_accessible_mission_indices = vec![1];
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        // A won mission is progress, not a candidate: neither the selection
        // nor the suggestion may keep offering it.
        assert!(!campaign.accessible_mission_indices.contains(&1));
        assert!(!campaign.pending_accessible_mission_indices.contains(&1));
        assert_ne!(campaign.suggested_next_mission(&profiles), Some(1));
        assert_eq!(campaign.missions[1].status, MissionStatus::Won);
    }

    /// `[0]` Sherwood HQ, `[1]` a real story mission, `[2]` mission 2's
    /// shape: a Pseudo blazon event on the non-loadable
    /// `Impossible_mission` with a zero beam-me quota. The Pseudo outranks
    /// the real mission by priority and is equally unaffordable, so the
    /// empty-purse waiver would pick it first if it were treated as
    /// playable.
    fn pseudo_gate_profiles() -> ProfileManager {
        let mut profiles = ProfileManager::new();
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            mission_type: MissionType::Hq,
            ..Default::default()
        });
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 2,
            mission_name: "Real Mission".into(),
            mission_filename: "S01_Not_VL".into(),
            mission_type: MissionType::Historical,
            priority: 2,
            min_ransom: 5_000,
            max_ransom: 200_000,
            max_gang_size: 10_000,
            life_time: 10,
            access_probability: 100,
            ..Default::default()
        });
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 3,
            mission_name: "Campaign Event".into(),
            mission_filename: "Impossible_mission".into(),
            mission_type: MissionType::Pseudo,
            priority: 1,
            min_ransom: 5_000,
            max_ransom: 200_000,
            max_gang_size: 10_000,
            life_time: 10,
            access_probability: 100,
            number_of_blazons_to_win: 3,
            peasant_to_blazon_quotation: 3,
            number_of_beam_mes: 0,
            ..Default::default()
        });
        profiles
    }

    fn pseudo_gate_campaign(profiles: &ProfileManager) -> Campaign {
        let mut campaign = achievement_test_campaign(profiles);
        campaign.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(0)),
            ..Default::default()
        });
        campaign.gang_indices = vec![0];
        campaign.mission_team_indices = vec![0];
        campaign
    }

    #[test]
    fn pseudo_next_mission_never_meets_team_requirements() {
        let profiles = pseudo_gate_profiles();
        let mut campaign = pseudo_gate_campaign(&profiles);
        campaign.next_mission_idx = Some(2);

        // Mission 2 is a Pseudo: beam_mes quota 0, no playable level. A
        // restored or mis-selected commit must never enable StartMission,
        // however complete the team looks.
        assert!(!campaign.mission_requirements_met(&profiles));
    }

    #[test]
    fn pseudo_mission_is_a_blazon_target_but_never_a_launch() {
        let mut profiles = pseudo_gate_profiles();
        profiles.missions[2].proto_level_filename = "Sherwood".into();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1, 2];
        campaign.blazon_mission_idx = Some(2);

        // The HUD's ConvertPeasants choice commits the Pseudo as the
        // blazon target. That commit is legitimate state, even though
        // the mission can never be launched through beam-mes.
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert!(campaign.mission_is_pseudo(2, &profiles));

        // The launch boundary refuses it and returns to Sherwood with
        // the Pseudo still the blazon candidate.
        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        assert_eq!(campaign.determine_next_mission(&sim, &profiles), 0);
        assert_eq!(campaign.current_mission_idx, Some(0));
        assert_eq!(campaign.next_mission_idx, None);
        assert_eq!(campaign.blazon_mission_idx, Some(2));
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));

        // Forcing follows the same target/launch split.
        assert!(campaign.force_next_mission(&profiles, 2));
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert_eq!(
            campaign.force_next_mission_by_name(
                &mut profiles,
                "Impossible_mission",
                "Sherwood",
                true
            ),
            Some(2)
        );
        campaign.next_mission_idx = None;
        assert_eq!(campaign.determine_next_mission(&sim, &profiles), 0);

        // A won Pseudo cannot be replayed as a playable mission.
        campaign.missions[2].status = MissionStatus::Won;
        campaign.accessible_mission_indices = vec![1];
        assert!(campaign.select_next_mission(Some(2), &profiles).is_err());
        assert!(!campaign.force_next_mission(&profiles, 2));

        // With no Pseudo blazon candidate, suggestion picks the real
        // mission; a committed Pseudo remains authoritative as target.
        campaign.missions[2].status = MissionStatus::Available;
        campaign.blazon_mission_idx = None;
        campaign.accessible_mission_indices = vec![1, 2];
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(1));
        campaign.next_mission_idx = Some(2);
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    #[test]
    fn refused_pseudo_suppresses_singleton_auto_launch() {
        let profiles = pseudo_gate_profiles();
        let mut campaign = pseudo_gate_campaign(&profiles);
        // The Pseudo is committed as the next mission (the HUD's blazon
        // choice) but no blazon candidate is pending, so only the
        // refused-commit guard -- not the pending-Pseudo guard -- can
        // suppress the singleton auto-launch below.
        campaign.next_mission_idx = Some(2);
        campaign.accessible_mission_indices = vec![1];

        // Setup proof: derivation leaves exactly the one playable mission
        // (mission 1 is already accessible; the Pseudo's 5_000 minimum
        // ransom exceeds the default purse of 100 and the pool is
        // non-empty, so no waiver re-adds it). With two accessible
        // missions the singleton shortcut could never fire and this test
        // would pass for the wrong reason.
        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        let mut probe = campaign.clone();
        probe.determine_accessible_missions(&sim, &profiles);
        assert_eq!(
            probe.accessible_mission_indices,
            vec![1],
            "derivation must leave exactly the playable mission"
        );
        assert!(!profiles.missions[1].pass_through_hq);

        let launched = campaign.determine_next_mission(&sim, &profiles);

        // Returns to Sherwood instead of auto-launching mission 1, and
        // the refused Pseudo survives as the blazon candidate.
        assert_eq!(launched, 0);
        assert_eq!(campaign.current_mission_idx, Some(0));
        assert_eq!(campaign.next_mission_idx, None);
        assert_eq!(campaign.blazon_mission_idx, Some(2));
        assert!(
            campaign.accessible_mission_indices.contains(&2),
            "the refused Pseudo must be restored to the accessible list: {:?}",
            campaign.accessible_mission_indices
        );
        assert!(campaign.accessible_mission_indices.contains(&1));
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    #[test]
    fn empty_purse_waiver_prefers_playable_then_falls_back_to_pseudo() {
        let profiles = pseudo_gate_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.set_value(CampaignValue::Ransom, 100);
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        // Both missions are unaffordable, so only the waiver can offer
        // one. It must offer the real story mission, not the Pseudo
        // event the Sherwood zone can never admit a team into.
        assert!(
            campaign.accessible_mission_indices.contains(&1),
            "the real mission must stay reachable: {:?}",
            campaign.accessible_mission_indices
        );
        assert!(!campaign.accessible_mission_indices.contains(&2));

        // If only the Pseudo is reachable, the waiver still offers it
        // as the blazon candidate instead of stranding the campaign.
        let mut profiles = profiles.clone();
        profiles.missions[1].missions_required_to_be_done = vec![profiles.missions[2].id];
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.set_value(CampaignValue::Ransom, 100);
        campaign.determine_accessible_missions(&sim, &profiles);
        assert!(
            campaign.accessible_mission_indices.contains(&2),
            "the lone Pseudo must stay reachable: {:?}",
            campaign.accessible_mission_indices
        );
        assert_eq!(campaign.blazon_mission_idx, Some(2));
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    /// A Pseudo pending as the blazon choice (`blazon_mission_idx`,
    /// no launch commit) that derivation drops from the pool is
    /// restored to the blazon slot and the pool, and the singleton
    /// shortcut stays suppressed so Sherwood is returned instead of
    /// auto-launching the lone surviving playable mission.
    #[test]
    fn pending_pseudo_blazon_restored_when_derivation_drops_it() {
        let mut profiles = pseudo_gate_profiles();
        // The chance filter drops the Pseudo from the re-derived pool
        // before the blazon filter can claim the slot: zero access
        // probability, and (as a second tie-break) the same location
        // as the real mission at a worse priority. Derivation keeps
        // only the real mission and clears the blazon slot; the
        // pending capture is the only thing remembering the choice.
        profiles.missions[2].access_probability = 0;
        profiles.missions[2].priority = 3;
        profiles.missions[2].location = profiles.missions[1].location;
        let mut campaign = pseudo_gate_campaign(&profiles);
        campaign.set_value(CampaignValue::Ransom, 10_000);
        campaign.blazon_mission_idx = Some(2);
        campaign.next_mission_idx = None;
        campaign.current_mission_idx = Some(0);

        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        assert_eq!(campaign.determine_next_mission(&sim, &profiles), 0);

        // Sherwood is returned (the singleton shortcut is suppressed by
        // the pending capture), the Pseudo is restored to the blazon
        // slot, and it is pushed back into the accessible pool.
        assert_eq!(campaign.current_mission_idx, Some(0));
        assert_eq!(campaign.next_mission_idx, None);
        assert_eq!(campaign.blazon_mission_idx, Some(2));
        assert!(campaign.is_mission_accessible(2));
        assert!(campaign.is_mission_accessible(1));
        assert_ne!(campaign.missions[2].status, MissionStatus::Won);
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    /// A zero-blazon Pseudo that is the pending blazon choice is won
    /// by the empty-pseudo loop inside `determine_next_mission`. The
    /// restoration gate then refuses it (`mission_can_be_offered` is
    /// false for a won mission): its status is not reset and it must
    /// not be suggested again.
    #[test]
    fn zero_blazon_pending_pseudo_won_by_empty_loop_not_restored() {
        let mut profiles = pseudo_gate_profiles();
        profiles.missions[2].number_of_blazons_to_win = 0;
        // Distinct locations keep both missions in the derivation pool,
        // so the empty-pseudo loop is what resolves the Pseudo.
        profiles.missions[1].location = crate::profiles::MissionLocation::Nottingham;
        profiles.missions[2].location = crate::profiles::MissionLocation::Sherwood;
        let mut campaign = pseudo_gate_campaign(&profiles);
        campaign.set_value(CampaignValue::Ransom, 10_000);
        campaign.blazon_mission_idx = Some(2);
        campaign.next_mission_idx = None;
        campaign.current_mission_idx = Some(0);

        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        assert_eq!(campaign.determine_next_mission(&sim, &profiles), 0);

        assert_eq!(campaign.current_mission_idx, Some(0));
        assert_eq!(campaign.next_mission_idx, None);
        // Won by the empty loop and never resurrected: a pool push
        // would have reset its status to Available. The pool entry
        // the loop won in place is left where it was, but no reader
        // offers a won mission, so it is never suggested.
        assert_eq!(campaign.missions[2].status, MissionStatus::Won);
        assert!(!campaign.mission_can_be_offered(2));
        assert_eq!(campaign.suggested_next_mission(&profiles), Some(1));
    }

    /// Crediting blazons to the requirement must consume the armed
    /// Pseudo: the conversion path credits `BLAZON_VALUE` exactly like
    /// `buy_blazon` does, and only the consume cascade marks the Pseudo
    /// won, drops it from the accessible pool, and re-derives. Without
    /// it a full conversion left the balance at the threshold forever
    /// (H39/H40 release-gate evidence).
    #[test]
    fn credited_blazons_consume_the_armed_pseudo() {
        let profiles = pseudo_gate_profiles();
        let mut campaign = pseudo_gate_campaign(&profiles);
        campaign.blazon_mission_idx = Some(2);
        campaign.accessible_mission_indices = vec![1, 2];

        campaign.add_value(CampaignValue::Blazon, 3);
        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        assert!(campaign.try_consume_blazons_for_pseudo_in_sherwood(&sim, &profiles));

        assert_eq!(campaign.missions[2].status, MissionStatus::Won);
        assert!(!campaign.accessible_mission_indices.contains(&2));
        assert_eq!(campaign.next_mission_idx, None);
        assert_eq!(campaign.get_value(CampaignValue::Blazon), 0);
        assert_ne!(campaign.suggested_next_mission(&profiles), Some(2));
    }

    #[test]
    fn restored_save_with_pseudo_next_does_not_enable_start() {
        let profiles = pseudo_gate_profiles();
        let mut campaign = pseudo_gate_campaign(&profiles);
        campaign.next_mission_idx = Some(2);

        // A save/restore round-trip keeps the committed index verbatim;
        // the gate, not the restore, is what refuses it.
        let bytes = bitcode::encode(&campaign);
        let restored: Campaign = bitcode::decode(&bytes).expect("decode campaign snapshot");

        assert_eq!(restored.next_mission_idx, Some(2));
        assert!(!restored.mission_requirements_met(&profiles));
    }

    #[test]
    fn the_ransom_fallback_offers_one_obligatory_mission() {
        let mut profiles = progression_test_profiles();
        // Two obligatory story missions, both unaffordable: the waiver must
        // not put both in the candidate list, where the obligation filter
        // would (rightly) treat the pair as impossible data and panic.
        profiles.missions[1].obligatory = true;
        profiles.missions[1].min_ransom = 5_000;
        profiles.missions[2].obligatory = true;
        profiles.missions[2].missions_required_to_be_done.clear();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.set_value(CampaignValue::Ransom, 100);
        let sim = crate::sim_rng::SimulationContext::with_seed(1);

        campaign.determine_accessible_missions(&sim, &profiles);

        assert_eq!(campaign.accessible_mission_indices.len(), 1);
        assert!(campaign.accessible_mission_indices.contains(&1));
    }

    #[test]
    fn campaign_complete_requires_the_h12_boundary() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);

        // Winning the rest of the catalogue is not completion: a demo can
        // reach 100% without crossing the full game's H12 boundary.
        campaign.missions[1].status = MissionStatus::Won;
        assert!(!campaign.is_complete(&profiles));

        // H12 (profile id 0x4948) is the canonical completion boundary.
        campaign.missions[2].status = MissionStatus::Won;
        assert!(campaign.is_complete(&profiles));
    }

    #[test]
    fn recommitting_the_committed_mission_is_a_no_op() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1, 2];

        campaign.select_next_mission(Some(1), &profiles).unwrap();
        let accessible = campaign.accessible_mission_indices.clone();
        assert_eq!(campaign.next_mission_idx, Some(1));

        // Backing out to the map and re-picking the same mission: by index…
        campaign.select_next_mission(Some(1), &profiles).unwrap();
        // …and through `None`, which older recordings used to cancel a commit.
        campaign.select_next_mission(None, &profiles).unwrap();

        assert_eq!(campaign.next_mission_idx, Some(1));
        assert_eq!(campaign.accessible_mission_indices, accessible);
        assert_eq!(campaign.history_replay_mission_idx, None);
    }

    /// Re-selecting the currently committed mission is a no-op while it is
    /// still in progress, but once the mission has been completed the same
    /// selection is a legitimate history-replay request: it must capture the
    /// practice-return snapshot and route into the replay transition rather
    /// than being silently dropped.
    #[test]
    fn recommitting_a_completed_mission_replays_its_history() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1, 2];

        campaign.select_next_mission(Some(1), &profiles).unwrap();
        campaign.missions[1].status = MissionStatus::Won;
        assert_eq!(campaign.next_mission_idx, Some(1));
        assert!(!campaign.is_mission_accessible(1));

        campaign.select_next_mission(Some(1), &profiles).unwrap();

        assert_eq!(campaign.history_replay_mission_idx, Some(1));
        assert_eq!(campaign.next_mission_idx, Some(1));
        assert!(campaign.practice_return_snapshot.is_some());
    }

    #[test]
    fn switching_the_commit_to_another_accessible_mission_works() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1, 2];

        campaign.select_next_mission(Some(1), &profiles).unwrap();
        campaign.select_next_mission(Some(2), &profiles).unwrap();

        assert_eq!(campaign.next_mission_idx, Some(2));
        assert!(!campaign.accessible_mission_indices.contains(&2));
    }

    /// D19 (#92/#93): while a completed mission's practice return is pending,
    /// switching to a different, accessible mission must be refused and leave
    /// campaign and practice state untouched. Pre-fix this silently
    /// re-committed the other mission and later panicked in
    /// `record_mission_attempt` against the wrong checkpoint.
    #[test]
    fn selecting_a_different_mission_during_pending_practice_is_refused() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;

        // Start practice for the completed mission 2: this captures the
        // pre-selection return snapshot and marks the replay target.
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        assert_eq!(campaign.history_replay_mission(), Some(2));
        assert!(campaign.practice_return_snapshot.is_some());

        let before = bitcode::encode(&campaign);

        // Mission 1 is accessible. Switching to it must return the named
        // refusal and leave the pending practice state untouched.
        assert_eq!(
            campaign.select_next_mission(Some(1), &profiles),
            Err(MissionSelectionError::PracticeReturnPending { requested: 1 })
        );

        assert_eq!(
            bitcode::encode(&campaign),
            before,
            "a refused mission switch must leave all campaign and practice state unchanged"
        );
        assert_eq!(campaign.history_replay_mission(), Some(2));
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert_eq!(campaign.accessible_mission_indices, vec![1]);
    }

    #[test]
    fn reselecting_the_pending_practice_mission_is_an_idempotent_noop() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        let before = bitcode::encode(&campaign);

        assert_eq!(campaign.select_next_mission(Some(2), &profiles), Ok(()));
        assert_eq!(bitcode::encode(&campaign), before);
    }

    #[test]
    fn forcing_a_different_mission_during_pending_practice_is_refused() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        let before = bitcode::encode(&campaign);

        campaign.force_next_mission(&profiles, 1);

        assert_eq!(bitcode::encode(&campaign), before);
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert_eq!(campaign.history_replay_mission(), Some(2));
    }

    #[test]
    fn forcing_a_different_mission_by_name_during_pending_practice_is_refused() {
        let mut profiles = achievement_test_profiles();
        profiles.missions[1].mission_filename = "mission-one".into();
        profiles.missions[1].proto_level_filename = "proto-one".into();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        let before = bitcode::encode(&campaign);
        let profile_count = profiles.missions.len();

        let selected =
            campaign.force_next_mission_by_name(&mut profiles, "mission-one", "proto-one", true);

        assert_eq!(selected, None);
        assert_eq!(bitcode::encode(&campaign), before);
        assert_eq!(profiles.missions.len(), profile_count);
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert_eq!(campaign.history_replay_mission(), Some(2));

        let selected =
            campaign.force_next_mission_by_name(&mut profiles, "new-mission", "new-proto", true);
        assert_eq!(selected, None);
        assert_eq!(bitcode::encode(&campaign), before);
        assert_eq!(profiles.missions.len(), profile_count);
    }

    #[test]
    fn refused_switch_still_allows_the_original_practice_to_complete() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;
        campaign.set_value(CampaignValue::Score, 17);
        campaign.set_value(CampaignValue::Ransom, 321);
        let expected_values = bitcode::encode(&campaign.values);

        campaign.select_next_mission(Some(2), &profiles).unwrap();
        assert_eq!(
            campaign.select_next_mission(Some(1), &profiles),
            Err(MissionSelectionError::PracticeReturnPending { requested: 1 })
        );

        campaign.current_mission_idx = Some(2);
        campaign.next_mission_idx = None;
        campaign.set_value(CampaignValue::Score, 9_999);
        campaign.set_value(CampaignValue::Ransom, 0);
        campaign.record_mission_attempt(
            2,
            MissionAttemptOutcome::Won,
            Some(123_456),
            Some(987_654),
            80,
            crate::engine::SimConfig::default(),
            &crate::mission_stat::MissionStat::default(),
            None,
        );

        assert_eq!(campaign.history_replay_mission(), None);
        assert!(campaign.practice_return_snapshot.is_none());
        assert_eq!(bitcode::encode(&campaign.values), expected_values);
        let attempts = campaign.missions[2].attempt_history().attempts();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].kind(),
            crate::campaign_history::MissionAttemptKind::HistoryReplay
        );
    }

    #[test]
    #[should_panic(expected = "locked mission 2 is neither accessible nor completed")]
    fn selecting_a_locked_mission_still_fails_loudly() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.select_next_mission(Some(2), &profiles).unwrap();
    }

    #[test]
    fn mission_availability_predicates_match_commit_admission() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        assert!(campaign.is_mission_accessible(1));
        assert!(!campaign.is_mission_accessible(2));

        // Neither accessible nor completed: exactly the pair the commit
        // assertion rejects.
        assert!(!campaign.is_mission_replayable(2));
        campaign.missions[2].status = MissionStatus::Won;
        assert!(campaign.is_mission_replayable(2));
    }

    #[test]
    fn completed_missions_still_select_as_history_replays() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.accessible_mission_indices = vec![1];
        campaign.missions[2].status = MissionStatus::Won;

        campaign.select_next_mission(Some(2), &profiles).unwrap();

        assert_eq!(campaign.history_replay_mission_idx, Some(2));
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert!(campaign.practice_return_snapshot.is_some());
    }

    #[test]
    fn restart_snapshot_is_finite_and_native_bitcode_roundtrips() {
        let mut campaign = Campaign::default();
        campaign.set_value(CampaignValue::Score, 17);
        campaign.snapshot();
        campaign.set_value(CampaignValue::Score, 99);

        let bytes = bitcode::encode(&campaign);
        let mut restored: Campaign = bitcode::decode(&bytes).expect("decode campaign snapshot");
        assert!(restored.restore_snapshot());
        assert_eq!(restored.get_value(CampaignValue::Score), 17);
        assert!(restored.pre_mission_snapshot.is_none());
    }

    #[test]
    fn any_once_earns_immediately_but_all_required_waits_for_complete_path() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        let context = AchievementRunContext::default();

        campaign.missions[1].status = MissionStatus::Won;
        let pile = record_and_attest_achievement_attempt(
            &mut campaign,
            1,
            achievement_results_for([
                (
                    AchievementId::PileOBones,
                    crate::achievement::AchievementEvaluation::Earned,
                ),
                (
                    AchievementId::CleanHands,
                    crate::achievement::AchievementEvaluation::Earned,
                ),
            ]),
            context,
            &profiles,
        );
        assert!(pile.newly_earned.contains(AchievementId::PileOBones));
        assert_eq!(
            campaign
                .achievement_aggregation(&profiles)
                .get(AchievementId::CleanHands)
                .status,
            crate::achievement::AchievementAggregationStatus::InProgress
        );
    }

    #[test]
    fn lost_and_interrupted_attempts_remain_history_but_never_expand_required_wins() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.current_mission_idx = Some(1);
        campaign.missions[1].status = MissionStatus::Lost;
        campaign.record_mission_attempt(
            1,
            MissionAttemptOutcome::Lost,
            Some(90),
            Some(0xcafe),
            40,
            crate::engine::SimConfig::default(),
            &crate::mission_stat::MissionStat::default(),
            None,
        );
        campaign.current_mission_idx = Some(1);
        campaign.record_mission_attempt(
            1,
            MissionAttemptOutcome::Interrupted,
            Some(95),
            Some(0xcafe),
            20,
            crate::engine::SimConfig::default(),
            &crate::mission_stat::MissionStat::default(),
            None,
        );

        campaign.missions[2].status = MissionStatus::Won;
        record_and_attest_achievement_attempt(
            &mut campaign,
            2,
            achievement_results(
                AchievementId::Ghost,
                crate::achievement::AchievementEvaluation::Earned,
            ),
            AchievementRunContext::default(),
            &profiles,
        );

        assert!(campaign.achievement_envelope_complete(&profiles));
        assert_eq!(
            campaign.required_achievement_mission_ids(&profiles),
            BTreeSet::from([0x4948]),
            "only won missions on the completed path belong to the envelope"
        );
        assert_eq!(campaign.mission_attempts(1).unwrap().len(), 2);
        assert!(
            campaign
                .achievement_aggregation(&profiles)
                .earned()
                .contains(AchievementId::Ghost)
        );
    }

    #[test]
    fn eligible_history_replay_fills_all_required_badge_after_campaign_completion() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        let context = AchievementRunContext::default();

        campaign.missions[1].status = MissionStatus::Won;
        record_and_attest_achievement_attempt(
            &mut campaign,
            1,
            achievement_results(
                AchievementId::CleanHands,
                crate::achievement::AchievementEvaluation::Earned,
            ),
            context,
            &profiles,
        );
        campaign.missions[2].status = MissionStatus::Won;
        let missed = record_and_attest_achievement_attempt(
            &mut campaign,
            2,
            achievement_results(
                AchievementId::CleanHands,
                crate::achievement::AchievementEvaluation::Failed,
            ),
            context,
            &profiles,
        );
        assert!(missed.newly_earned.is_empty());
        assert_eq!(
            campaign
                .achievement_aggregation(&profiles)
                .get(AchievementId::CleanHands)
                .status,
            crate::achievement::AchievementAggregationStatus::MissingRequirements
        );

        let required_before = campaign.required_achievement_mission_ids(&profiles);
        campaign.select_next_mission(Some(2), &profiles).unwrap();
        campaign.snapshot_with_simulation(7, crate::engine::SimConfig::default());
        campaign.current_mission_idx = Some(2);
        let replay = record_and_attest_achievement_attempt(
            &mut campaign,
            2,
            achievement_results(
                AchievementId::CleanHands,
                crate::achievement::AchievementEvaluation::Earned,
            ),
            context,
            &profiles,
        );
        assert!(replay.newly_earned.contains(AchievementId::CleanHands));
        assert_eq!(
            campaign.required_achievement_mission_ids(&profiles),
            required_before,
            "history replay must not enlarge the frozen campaign path"
        );
        assert_eq!(
            campaign.mission_attempts(2).unwrap().last().unwrap().kind(),
            MissionAttemptKind::HistoryReplay
        );
        assert!(
            campaign
                .earned_achievements(&profiles)
                .contains(AchievementId::CleanHands)
        );
    }

    #[test]
    fn achievement_attestation_rejects_foreign_stale_and_conflicting_keys() {
        let mut profiles = ProfileManager::new();
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 42,
            mission_type: MissionType::Historical,
            ..Default::default()
        });
        let mut campaign = Campaign::default();
        campaign.missions.push(Mission {
            profile_idx: Some(0),
            ..Mission::new()
        });
        campaign.current_mission_idx = Some(0);
        campaign.record_mission_attempt(
            0,
            MissionAttemptOutcome::Won,
            Some(100),
            Some(0xcafe),
            60,
            crate::engine::SimConfig::default(),
            &crate::mission_stat::MissionStat::default(),
            Some(achievement_results(
                AchievementId::Ghost,
                crate::achievement::AchievementEvaluation::Earned,
            )),
        );
        let key = campaign.latest_mission_attempt_key().unwrap();
        assert!(matches!(
            campaign.attest_mission_achievement_attempt(
                crate::campaign_history::MissionAttemptKey {
                    campaign_run_id: key.campaign_run_id + 1,
                    sequence: key.sequence,
                },
                AchievementUnlockPolicy::default(),
                AchievementRunContext::default(),
                &profiles,
            ),
            Err(MissionAchievementAttestationError::CampaignRunMismatch { .. })
        ));
        assert!(matches!(
            campaign.attest_mission_achievement_attempt(
                crate::campaign_history::MissionAttemptKey {
                    campaign_run_id: key.campaign_run_id,
                    sequence: key.sequence + 1,
                },
                AchievementUnlockPolicy::default(),
                AchievementRunContext::default(),
                &profiles,
            ),
            Err(MissionAchievementAttestationError::AttemptNotFound(_))
        ));
        campaign
            .attest_mission_achievement_attempt(
                key,
                AchievementUnlockPolicy::default(),
                AchievementRunContext::default(),
                &profiles,
            )
            .unwrap();
        let duplicate = campaign
            .attest_mission_achievement_attempt(
                key,
                AchievementUnlockPolicy::default(),
                AchievementRunContext::default(),
                &profiles,
            )
            .unwrap();
        assert!(duplicate.newly_earned.is_empty());
        assert!(matches!(
            campaign.attest_mission_achievement_attempt(
                key,
                AchievementUnlockPolicy {
                    enabled: false,
                    ..AchievementUnlockPolicy::default()
                },
                AchievementRunContext::default(),
                &profiles,
            ),
            Err(MissionAchievementAttestationError::ConflictingAttestation { .. })
        ));
    }

    #[test]
    fn original_save_history_retains_recent_order_without_fabricating_evidence() {
        let mut campaign = Campaign::default();
        let mut won = Mission::new();
        won.status = MissionStatus::Won;
        campaign.missions.push(won);
        let mut lost = Mission::new();
        lost.status = MissionStatus::Lost;
        campaign.missions.push(lost);
        campaign.missions.push(Mission::new());

        campaign.reconstruct_original_save_history(&[2, 1, 2]);

        assert_eq!(campaign.recent_campaign_mission_indices(), vec![2, 1, 2]);
        assert_eq!(campaign.history_totals().attempts, 4);
        assert_eq!(campaign.history_totals().wins, 1);
        assert_eq!(campaign.history_totals().unknown_outcomes, 3);
        for attempt in campaign
            .missions
            .iter()
            .flat_map(|mission| mission.attempt_history().attempts())
        {
            assert_eq!(
                attempt.source(),
                crate::campaign_history::MissionAttemptSource::OriginalSaveImport
            );
            assert!(attempt.stats().is_empty());
            assert_eq!(attempt.rules(), None);
            assert_eq!(attempt.achievements(), None);
        }
        campaign.validate_history_schema().unwrap();
    }

    #[test]
    fn completed_demo_catalogue_does_not_award_full_campaign_mastery() {
        let mut profiles = achievement_test_profiles();
        profiles.missions.pop();
        let mut campaign = achievement_test_campaign(&profiles);
        for mission in &mut campaign.missions {
            mission.status = MissionStatus::Won;
        }
        assert_eq!(campaign.get_progression(&profiles), 100);
        assert!(!campaign.achievement_envelope_complete(&profiles));
    }

    #[test]
    fn incomplete_imported_campaign_history_never_fabricates_an_envelope_badge() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[2].status = MissionStatus::Won;

        campaign.reconstruct_original_save_history(&[]);
        assert!(campaign.achievement_envelope_complete(&profiles));
        let summary = campaign.achievement_aggregation(&profiles);
        for id in AchievementId::ALL {
            if id.aggregation_policy() == AchievementAggregationPolicy::MissionOnly {
                continue;
            }
            assert_eq!(
                summary.get(id).status,
                crate::achievement::AchievementAggregationStatus::Unverifiable,
                "aggregate-only import must not fabricate {id:?} evidence"
            );
        }
        assert!(summary.earned().is_empty());
    }

    #[test]
    fn history_replay_restores_full_preselection_state_and_keeps_attempt_badges() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        campaign.missions[1].status = MissionStatus::Won;
        campaign.missions[1].age = 4;
        campaign.current_mission_idx = Some(0);
        campaign.last_mission_idx = Some(2);
        campaign.next_mission_idx = Some(2);
        campaign.blazon_mission_idx = Some(2);
        campaign.accessible_mission_indices = vec![2];
        campaign.pending_accessible_mission_indices = vec![0];
        campaign.set_value(CampaignValue::Score, 17);
        campaign.set_value(CampaignValue::Ransom, 321);
        campaign.set_value(CampaignValue::Custom1, 44);
        campaign.ares = 6;
        let mut robin = PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(3)),
            ..Default::default()
        };
        robin.status.num_ales = 1;
        robin.status.num_arrows = 2;
        robin.status.num_apples = 3;
        robin.status.num_rations = 4;
        robin.status.num_stones = 5;
        robin.status.num_wasp_nests = 6;
        robin.status.num_nets = 7;
        robin.status.num_plants = 8;
        robin.status.num_purses = 9;
        robin.status.human_status.hand_to_hand.experience = 77;
        campaign.characters.push(robin);
        campaign.gang_indices = vec![0];
        campaign.reservist_indices = vec![0];
        campaign.mission_team_indices = vec![0];
        campaign.peasant_names = vec!["Alys".into()];
        campaign.collected_relics = vec![11, 22];
        campaign.production_sectors[0].amount = 13;
        campaign.deeds.workers.insert(0);
        campaign.deeds.purchased_banners.insert(123, 2);

        let expected_values = bitcode::encode(&campaign.values);
        let expected_deeds = bitcode::encode(&campaign.deeds);
        let expected_character = campaign.characters[0].status.clone();
        let expected_production = bitcode::encode(&campaign.production_sectors);

        campaign.select_next_mission(Some(1), &profiles).unwrap();
        assert_eq!(campaign.history_replay_mission(), Some(1));
        campaign.validate_history_schema().unwrap();
        let json_practice = serde_json::to_string(&campaign)
            .expect("practice return state must serialize into a native save");
        campaign = serde_json::from_str(&json_practice)
            .expect("practice return state must deserialize from a native save");
        let encoded_practice = bitcode::encode(&campaign);
        campaign = bitcode::decode(&encoded_practice)
            .expect("practice return state must survive native snapshot serialization");
        campaign.snapshot_with_simulation(7, crate::engine::SimConfig::default());
        campaign.current_mission_idx = Some(1);
        campaign.next_mission_idx = None;
        campaign.last_mission_idx = Some(0);
        campaign.blazon_mission_idx = None;
        campaign.accessible_mission_indices.clear();
        campaign.pending_accessible_mission_indices.clear();
        campaign.ares = 9;
        campaign.missions[1].status = MissionStatus::Lost;
        campaign.missions[1].age = 99;
        campaign.set_value(CampaignValue::Score, 9_999);
        campaign.set_value(CampaignValue::Ransom, 0);
        campaign.characters[0].status = crate::pc_status::PcStatus::default();
        campaign.gang_indices.clear();
        campaign.reservist_indices.clear();
        campaign.mission_team_indices.clear();
        campaign.peasant_names.clear();
        campaign.collected_relics.clear();
        campaign.production_sectors[0].amount = 0;
        campaign.deeds.lost_members.insert(0);
        campaign.deeds.workers.clear();
        campaign.deeds.purchased_banners.insert(123, 3);

        let stat = crate::mission_stat::MissionStat {
            added_score: 123,
            ..Default::default()
        };
        let results = achievement_results(
            AchievementId::Ghost,
            crate::achievement::AchievementEvaluation::Earned,
        );
        campaign.record_mission_attempt(
            1,
            crate::campaign_history::MissionAttemptOutcome::Won,
            Some(123_456),
            Some(987_654),
            80,
            crate::engine::SimConfig::default(),
            &stat,
            Some(results),
        );

        assert_eq!(campaign.current_mission_idx, Some(0));
        assert_eq!(campaign.last_mission_idx, Some(2));
        assert_eq!(campaign.next_mission_idx, Some(2));
        assert_eq!(campaign.blazon_mission_idx, Some(2));
        assert_eq!(campaign.history_replay_mission(), None);
        assert!(campaign.practice_return_snapshot.is_none());
        assert!(campaign.pre_mission_snapshot.is_none());
        assert_eq!(campaign.pre_mission_rng_seed, None);
        assert_eq!(campaign.pre_mission_sim_config, None);
        assert!(!campaign.pre_mission_was_preselected);
        assert_eq!(bitcode::encode(&campaign.values), expected_values);
        assert_eq!(bitcode::encode(&campaign.deeds), expected_deeds);
        assert_eq!(campaign.ares, 6);
        assert_eq!(campaign.accessible_mission_indices, vec![2]);
        assert_eq!(campaign.pending_accessible_mission_indices, vec![0]);
        assert_eq!(campaign.missions[1].status, MissionStatus::Won);
        assert_eq!(campaign.missions[1].age, 4);
        assert_eq!(campaign.characters[0].status, expected_character);
        assert_eq!(campaign.gang_indices, vec![0]);
        assert_eq!(campaign.reservist_indices, vec![0]);
        assert_eq!(campaign.mission_team_indices, vec![0]);
        assert_eq!(campaign.peasant_names, vec!["Alys"]);
        assert_eq!(campaign.collected_relics, vec![11, 22]);
        assert_eq!(
            bitcode::encode(&campaign.production_sectors),
            expected_production
        );
        let attempts = campaign.missions[1].attempt_history().attempts();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].kind(),
            crate::campaign_history::MissionAttemptKind::HistoryReplay
        );
        assert_eq!(attempts[0].stats().added_score, Some(123));
        let key = campaign.latest_mission_attempt_key().unwrap();
        campaign
            .attest_mission_achievement_attempt(
                key,
                AchievementUnlockPolicy::default(),
                AchievementRunContext::default(),
                &profiles,
            )
            .unwrap();
        assert!(
            campaign
                .mission_achievement_badges(1)
                .unwrap()
                .contains(AchievementId::Ghost)
        );
        campaign.validate_history_schema().unwrap();
    }

    #[test]
    fn replay_playback_result_does_not_mutate_history() {
        let profiles = achievement_test_profiles();
        let mut campaign = achievement_test_campaign(&profiles);
        let update = record_and_attest_achievement_attempt(
            &mut campaign,
            1,
            achievement_results(
                AchievementId::Ghost,
                crate::achievement::AchievementEvaluation::Earned,
            ),
            AchievementRunContext {
                replay_playback: true,
                ..Default::default()
            },
            &profiles,
        );

        assert!(!update.persisted());
        assert!(update.newly_earned.is_empty());
        assert!(campaign.earned_achievements(&profiles).is_empty());
        let attempt = campaign.mission_attempts(1).unwrap().last().unwrap();
        assert!(
            attempt.achievements().is_some(),
            "raw result remains auditable"
        );
        assert!(
            attempt
                .achievement_attestation()
                .unwrap()
                .decision()
                .blockers
                .contains(crate::achievement::AchievementUnlockBlockers::REPLAY_PLAYBACK)
        );
    }

    fn profile_manager_with_robin_party() -> ProfileManager {
        let mut profiles = ProfileManager::new();
        for (idx, name) in [
            "Robin des villes",
            "Robin des bois",
            "Petit Jean",
            "Frere Tuck",
        ]
        .into_iter()
        .enumerate()
        {
            profiles.characters.push(crate::profiles::CharacterProfile {
                index: idx as u32,
                profile_name: name.to_string(),
                ..Default::default()
            });
        }
        profiles
    }

    #[test]
    fn campaign_values() {
        let mut c = Campaign::new();
        assert_eq!(c.get_value(CampaignValue::Amulets), 0);
        c.set_value(CampaignValue::Amulets, 100);
        assert_eq!(c.get_value(CampaignValue::Amulets), 100);
        c.add_value(CampaignValue::Amulets, 50);
        assert_eq!(c.get_value(CampaignValue::Amulets), 150);
        c.subtract_value(CampaignValue::Amulets, 30);
        assert_eq!(c.get_value(CampaignValue::Amulets), 120);
    }

    #[test]
    fn simulation_snapshot_records_explicit_preselection_mode() {
        let config = crate::engine::SimConfig::default();
        let mut campaign = Campaign {
            pre_mission_was_preselected: true,
            ..Default::default()
        };

        campaign.snapshot_with_simulation(11, config);
        assert!(!campaign.pre_mission_was_preselected);
        assert!(
            !campaign
                .pre_mission_snapshot
                .as_ref()
                .unwrap()
                .pre_mission_was_preselected
        );

        campaign.snapshot_preselected_with_simulation(22, config);
        assert!(campaign.pre_mission_was_preselected);
        assert!(
            campaign
                .pre_mission_snapshot
                .as_ref()
                .unwrap()
                .pre_mission_was_preselected
        );
    }

    #[test]
    fn campaign_gang() {
        let mut c = Campaign::new();
        c.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(0)),
            instanced: false,
            ..Default::default()
        });
        c.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(1)),
            instanced: false,
            ..Default::default()
        });
        let profiles = crate::profiles::ProfileManager::new();
        c.add_to_gang(0, &profiles);
        c.add_to_gang(1, &profiles);
        assert_eq!(c.get_size_of_gang(), 2);
        assert!(c.is_in_gang(CharacterProfileIdx(0)));
        c.move_to_reservists(0);
        assert_eq!(c.get_size_of_gang(), 1);
        assert!(!c.is_in_gang(CharacterProfileIdx(0)));
        c.move_to_gang(0, &profiles);
        assert_eq!(c.get_size_of_gang(), 2);
    }

    #[test]
    fn adding_the_same_vip_description_to_the_gang_is_idempotent() {
        let mut profiles = crate::profiles::ProfileManager::new();
        profiles.characters.push(crate::profiles::CharacterProfile {
            vip: true,
            ..Default::default()
        });
        let mut campaign = Campaign::new();
        campaign.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(0)),
            ..Default::default()
        });

        campaign.add_to_gang(0, &profiles);
        campaign.add_to_gang(0, &profiles);

        assert_eq!(campaign.gang_indices, [0]);
    }

    #[test]
    fn returning_reservist_scales_fractional_stats_before_conversion() {
        let profiles = crate::profiles::ProfileManager::new();
        let mut c = Campaign::new();
        let mut desc = PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(0)),
            ..Default::default()
        };
        desc.status.life_points = 50;
        desc.status.human_status.hand_to_hand.capacity = 10;
        desc.status.human_status.hand_to_hand.experience = 80;
        c.characters.push(desc);
        c.gang_indices.push(0);

        c.move_to_reservists(0);
        c.move_to_gang(0, &profiles);

        let status = &c.characters[0].status;
        assert_eq!(status.life_points, 75);
        assert_eq!(status.human_status.hand_to_hand.capacity, 11);
        assert_eq!(status.human_status.hand_to_hand.experience, 20);
    }

    #[test]
    fn campaign_from_profiles_seeds_only_forest_robin() {
        let profiles = profile_manager_with_robin_party();
        let c = Campaign::from_profiles(&profiles, DifficultyLevel::Medium);

        assert_eq!(c.gang_indices, vec![1]);
        assert_eq!(
            profiles.characters[c.gang_indices[0]].profile_name,
            "Robin des bois"
        );
        assert!(c.mission_team_indices.is_empty());
    }

    #[test]
    fn campaign_reset_seeds_only_forest_robin_team() {
        let profiles = profile_manager_with_robin_party();
        let mut c = Campaign::from_profiles(&profiles, DifficultyLevel::Medium);
        c.gang_indices = vec![0, 1, 2, 3];
        c.mission_team_indices = vec![0, 1, 2, 3];

        c.reset(&profiles, DifficultyLevel::Medium);

        assert_eq!(c.gang_indices, vec![1]);
        assert_eq!(c.mission_team_indices, vec![1]);
        assert_eq!(
            profiles.characters[c.gang_indices[0]].profile_name,
            "Robin des bois"
        );
    }

    #[test]
    fn campaign_mission_team() {
        let mut c = Campaign::new();
        c.add_to_mission_team(0);
        c.add_to_mission_team(1);
        assert_eq!(c.get_size_of_mission_team(), 2);
        assert!(c.is_in_mission_team(0));
        c.remove_from_mission_team(0);
        assert_eq!(c.get_size_of_mission_team(), 1);
        c.reset_mission_team();
        assert_eq!(c.get_size_of_mission_team(), 0);
    }

    #[test]
    fn campaign_serde_round_trip() {
        let mut c = Campaign::new();
        c.set_value(CampaignValue::Amulets, 42);
        c.ares = 3;
        c.peasant_names.push("Bob".into());
        c.collected_relics.push(7);

        let json = serde_json::to_string(&c).unwrap();
        let c2: Campaign = serde_json::from_str(&json).unwrap();

        assert_eq!(c2.get_value(CampaignValue::Amulets), 42);
        assert_eq!(c2.ares, 3);
        assert_eq!(c2.peasant_names, vec!["Bob"]);
        assert_eq!(c2.collected_relics, vec![7]);
    }

    #[test]
    fn campaign_set_ares_conditional() {
        let mut c = Campaign::new();
        c.set_ares(2);
        assert_eq!(c.get_ares(), 2);
        // -1 means "no change"
        c.set_ares_conditional(-1);
        assert_eq!(c.get_ares(), 2);
        // Any other value updates
        c.set_ares_conditional(5);
        assert_eq!(c.get_ares(), 5);
    }

    #[test]
    fn campaign_add_all_to_mission_team() {
        let mut c = Campaign::new();
        c.characters.push(PcDescription::default());
        c.characters.push(PcDescription::default());
        c.gang_indices = vec![0, 1];
        c.add_all_to_mission_team();
        assert_eq!(c.mission_team_indices, vec![0, 1]);
        // Adding a third gang member and re-calling replaces the team
        c.gang_indices.push(2);
        c.add_all_to_mission_team();
        assert_eq!(c.mission_team_indices, vec![0, 1, 2]);
    }

    #[test]
    fn campaign_find_character() {
        let mut c = Campaign::new();
        c.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(10)),
            ..Default::default()
        });
        c.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(20)),
            ..Default::default()
        });
        let team = vec![0, 1];
        assert!(c.find_character(CharacterProfileIdx(10), &team));
        assert!(c.find_character(CharacterProfileIdx(20), &team));
        assert!(!c.find_character(CharacterProfileIdx(30), &team));
        assert!(!c.find_character(CharacterProfileIdx(10), &[]));
    }

    #[test]
    fn winning_a_rescue_mission_recruits_its_named_characters() {
        // Shipped profile.cpf character order (indices 0..=9):
        // 0 RobinHood "Robin des bois", 1 RobinTown "Robin des bois",
        // 2 LittleJohn "Petit Jean", 3 Friar Tuck "Frere Tuck",
        // 4 Stuteley "Stutely", 5 WillScarlet "Will Ecarlate",
        // 6 LadyMarian "Lady Marianne", 7/8/9 peasants "Paysan A/B/C".
        // H39 mission 27 (slot 27, obligatory H09_Not_VL "Free Robin")
        // requires profile 6. Its only recruitment path is the S05 win
        // ("Save Marian") rescue table; the prerequisite chain
        // (H09 requires Emb09 done; Emb09 requires S05 done) guarantees
        // S05 is won before H09 is accessible. A mission won without
        // reaching its rescue script must still recruit, or the campaign
        // strands at the first mission that requires her. This cast is
        // the shipped order verbatim so the index assertions name the
        // same slots the game publishes.
        let cast = [
            ("Robin des bois", true),
            ("Robin des bois", true),
            ("Petit Jean", true),
            ("Frere Tuck", true),
            ("Stutely", true),
            ("Will Ecarlate", true),
            ("Lady Marianne", true),
            ("Paysan A", false),
            ("Paysan B", false),
            ("Paysan C", false),
        ];
        let mut profiles = ProfileManager::new();
        for (idx, (name, vip)) in cast.iter().enumerate() {
            profiles.characters.push(crate::profiles::CharacterProfile {
                index: idx as u32,
                profile_name: (*name).to_string(),
                vip: *vip,
                ..Default::default()
            });
        }
        profiles.missions.push(crate::profiles::MissionProfile {
            id: 0x5305,
            mission_name: "Save Marian".into(),
            mission_filename: "S05_Yrk_EC".into(),
            mission_type: MissionType::Historical,
            ..Default::default()
        });
        let mut campaign = Campaign::new();
        let mission_index = campaign.missions.len();
        campaign.missions.push(Mission {
            profile_idx: Some(mission_index as u32),
            ..Mission::new()
        });
        campaign.current_mission_idx = Some(mission_index);
        assert!(
            !campaign.is_in_gang(CharacterProfileIdx(6)),
            "Lady Marianne starts outside the gang"
        );

        let added = campaign.rescue_pcs_for_current_mission_win(
            &profiles,
            crate::player_profile::DifficultyLevel::Medium,
        );
        assert_eq!(added, 1, "S05 win rescues Lady Marianne exactly once");
        assert!(
            campaign.is_in_gang(CharacterProfileIdx(6)),
            "Lady Marianne is in the gang after the S05 win"
        );

        // Re-applying the won path (rollback replay applies the same
        // command twice) must not duplicate her or panic.
        let added_again = campaign.rescue_pcs_for_current_mission_win(
            &profiles,
            crate::player_profile::DifficultyLevel::Medium,
        );
        assert_eq!(added_again, 1);
        let gang_count = campaign
            .gang_indices
            .iter()
            .filter(|&&char_idx| {
                campaign.characters[char_idx].character_profile_idx == Some(CharacterProfileIdx(6))
            })
            .count();
        assert_eq!(
            gang_count, 1,
            "re-application must not duplicate the rescue"
        );
    }

    #[test]
    fn campaign_last_pseudo_mission_status() {
        let mut c = Campaign::new();
        assert_eq!(c.get_last_pseudo_mission_status(), MissionStatus::Available);
        c.last_pseudo_mission_status = MissionStatus::Won;
        assert_eq!(c.get_last_pseudo_mission_status(), MissionStatus::Won);
        c.reset_last_pseudo_mission_status();
        assert_eq!(c.get_last_pseudo_mission_status(), MissionStatus::Available);
    }

    #[test]
    fn campaign_sherwood_idx() {
        let c = Campaign::new();
        assert_eq!(c.get_sherwood_mission_idx(), 0);
    }

    #[test]
    fn campaign_accessible_mission_management() {
        let mut c = Campaign::new();
        // Create 3 dummy missions
        for _ in 0..3 {
            c.missions.push(Mission::new());
        }
        c.accessible_mission_indices = vec![0, 1, 2];
        c.missions[1].age = 5;

        // Remove mission 1
        c.remove_accessible_mission(1);
        assert_eq!(c.accessible_mission_indices, vec![0, 2]);
        assert_eq!(c.missions[1].age, 0); // age reset

        // Clear all
        c.missions[0].age = 3;
        c.missions[2].age = 7;
        c.clear_accessible_missions();
        assert!(c.accessible_mission_indices.is_empty());
        assert_eq!(c.missions[0].age, 0);
        assert_eq!(c.missions[2].age, 0);
    }

    #[test]
    fn campaign_swap_pending_to_accessible() {
        let mut c = Campaign::new();
        for _ in 0..4 {
            c.missions.push(Mission::new());
        }
        c.accessible_mission_indices = vec![0, 1];
        c.pending_accessible_mission_indices = vec![2, 3];
        c.missions[2].age = 2;
        c.missions[3].age = 4;

        c.swap_pending_to_accessible_missions();
        assert_eq!(c.accessible_mission_indices, vec![0, 1, 2, 3]);
        assert!(c.pending_accessible_mission_indices.is_empty());
        assert_eq!(c.missions[2].age, 0);
        assert_eq!(c.missions[3].age, 0);
    }

    #[test]
    fn campaign_force_next_mission() {
        let mut c = Campaign::new();
        let profiles = ProfileManager::new();
        c.characters.push(PcDescription::default());
        c.gang_indices = vec![0];

        for _ in 0..3 {
            c.missions.push(Mission::new());
        }

        assert!(c.force_next_mission(&profiles, 2));
        assert_eq!(c.next_mission_idx, Some(2));
        assert_eq!(c.mission_team_indices, vec![0]); // gang added to team
    }

    // ── Warcrime / carnage recruitment tests ──

    #[test]
    fn warcrime_no_soldiers() {
        // No soldiers at all → warcrime = 0 → min peasants only
        let count = calculate_warcrime_recruitment(0, 0, DifficultyLevel::Medium, 2, 5);
        assert_eq!(count, 2);
    }

    #[test]
    fn warcrime_all_alive_medium() {
        // All soldiers alive → warcrime = 1.0 → (u16)1.0 = 1 → min + 1*(max-min) = max
        let count = calculate_warcrime_recruitment(10, 0, DifficultyLevel::Medium, 2, 5);
        assert_eq!(count, 5);
    }

    #[test]
    fn warcrime_all_dead_medium() {
        // All soldiers dead → warcrime = 0.0 → (u16)0.0 = 0 → min
        let count = calculate_warcrime_recruitment(0, 10, DifficultyLevel::Medium, 2, 5);
        assert_eq!(count, 2);
    }

    #[test]
    fn warcrime_half_alive_medium() {
        // Half alive → min + trunc(0.5 * (max-min)) = 2 + 1.
        let count = calculate_warcrime_recruitment(5, 5, DifficultyLevel::Medium, 2, 5);
        assert_eq!(count, 3);
    }

    #[test]
    fn warcrime_all_alive_easy() {
        // Easy: warcrime = 1.0 - 0.5*(1.0-1.0) = 1.0 → max
        let count = calculate_warcrime_recruitment(10, 0, DifficultyLevel::Easy, 2, 5);
        assert_eq!(count, 5);
    }

    #[test]
    fn warcrime_all_dead_easy() {
        // Easy: warcrime = 0.5 → min + trunc(0.5 * 3) = 3.
        let count = calculate_warcrime_recruitment(0, 10, DifficultyLevel::Easy, 2, 5);
        assert_eq!(count, 3);
    }

    #[test]
    fn warcrime_all_alive_hard() {
        // Hard: warcrime = 1.0 - 2.0*(1.0-1.0) = 1.0 → max
        let count = calculate_warcrime_recruitment(10, 0, DifficultyLevel::Hard, 2, 5);
        assert_eq!(count, 5);
    }

    #[test]
    fn warcrime_all_dead_hard() {
        // Hard: warcrime = 1.0 - 2.0*(1.0-0.0) = -1.0 → clamped to 0 → min
        let count = calculate_warcrime_recruitment(0, 10, DifficultyLevel::Hard, 2, 5);
        assert_eq!(count, 2);
    }

    #[test]
    fn warcrime_half_alive_hard() {
        // Hard: warcrime = 1.0 - 2.0*(1.0-0.5) = 0.0 → min
        let count = calculate_warcrime_recruitment(5, 5, DifficultyLevel::Hard, 2, 5);
        assert_eq!(count, 2);
    }

    #[test]
    fn warcrime_min_equals_max() {
        // When min == max, always returns that value regardless of ratio
        let count = calculate_warcrime_recruitment(10, 0, DifficultyLevel::Medium, 3, 3);
        assert_eq!(count, 3);
    }

    fn perk_row_character(owned: &[Perk]) -> PcDescription {
        let mut description = PcDescription::default();
        for perk in owned {
            description.status.grant_perk(*perk);
        }
        description
    }

    /// The smallest purse that can pay for a perk and still keep a clover
    /// back for the death save.
    const PURSE_FOR_ONE_PERK: i32 =
        crate::pc_status::Perk::KeepMovingInCombat.cost() + MINIMUM_CLOVERS_AFTER_PURCHASE;

    #[test]
    fn perk_rows_cover_every_character_and_perk_in_order() {
        let characters = [perk_row_character(&[]), perk_row_character(&[])];
        let names = ["Robin".to_owned(), "Little John".to_owned()];
        let rows = perk_purchase_rows(&characters, &names, PURSE_FOR_ONE_PERK);

        assert_eq!(rows.len(), 2 * Perk::ALL.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.character_idx, (index / Perk::ALL.len()) as u16);
            assert_eq!(row.perk, Perk::ALL[index % Perk::ALL.len()]);
            assert_eq!(row.cost, row.perk.cost());
            assert_eq!(
                row.state,
                PerkPurchaseState::Affordable,
                "the row state comes from the same cost the row shows"
            );
        }
        assert_eq!(rows[0].character_name, "Robin");
        assert_eq!(rows[Perk::ALL.len()].character_name, "Little John");
    }

    #[test]
    fn perk_rows_name_the_reason_a_row_cannot_be_bought() {
        let characters = [perk_row_character(&[])];
        let names = ["Robin".to_owned()];
        let state = |clovers| perk_purchase_rows(&characters, &names, clovers)[0].state;

        assert_eq!(state(PURSE_FOR_ONE_PERK), PerkPurchaseState::Affordable);
        assert_eq!(
            state(crate::pc_status::Perk::KeepMovingInCombat.cost()),
            PerkPurchaseState::WouldSpendLastClover,
            "a purse holding exactly the cost would be emptied, losing the death save"
        );
        assert_eq!(
            state(crate::pc_status::Perk::KeepMovingInCombat.cost() - 1),
            PerkPurchaseState::Unaffordable
        );
        assert_eq!(state(0), PerkPurchaseState::Unaffordable);
    }

    #[test]
    fn perk_rows_report_owned_perks_for_the_character_that_bought_them() {
        let characters = [
            perk_row_character(&[Perk::KeepMovingInCombat]),
            perk_row_character(&[Perk::AutoLoot, Perk::NoFriendlyFireDamage]),
        ];
        let names = ["Robin".to_owned(), "Little John".to_owned()];
        let rows = perk_purchase_rows(&characters, &names, PURSE_FOR_ONE_PERK);

        let robin = rows
            .iter()
            .find(|row| row.character_idx == 0 && row.perk == Perk::KeepMovingInCombat)
            .expect("Robin's keep-moving row");
        assert_eq!(robin.state, PerkPurchaseState::Owned);

        let john_auto = rows
            .iter()
            .find(|row| row.character_idx == 1 && row.perk == Perk::AutoLoot)
            .expect("Little John's auto-loot row");
        assert_eq!(john_auto.state, PerkPurchaseState::Owned);

        let john_knockback = rows
            .iter()
            .find(|row| row.character_idx == 1 && row.perk == Perk::NoFriendlyFireKnockback)
            .expect("Little John's knockback row");
        assert_eq!(john_knockback.state, PerkPurchaseState::Affordable);
        assert_eq!(
            rows.iter()
                .filter(|row| row.state == PerkPurchaseState::Owned)
                .count(),
            3,
            "only the three explicitly granted perks are owned"
        );
    }

    #[test]
    fn an_owned_row_says_owned_even_with_no_clovers_in_the_purse() {
        let characters = [perk_row_character(&[Perk::KeepMovingInCombat])];
        let names = ["Robin".to_owned()];
        let row = perk_purchase_rows(&characters, &names, 0)
            .into_iter()
            .find(|row| row.perk == Perk::KeepMovingInCombat)
            .expect("Robin's keep-moving row");
        assert_eq!(
            row.state,
            PerkPurchaseState::Owned,
            "ownership is the more useful fact to show than an empty purse"
        );
    }

    #[test]
    fn campaign_perk_rows_read_the_live_clover_balance() {
        let mut campaign = Campaign::default();
        campaign.characters.push(perk_row_character(&[]));
        let names = ["Robin".to_owned()];
        let state = |campaign: &Campaign| campaign.perk_purchase_rows(&names)[0].state;

        campaign.set_value(CampaignValue::Amulets, PURSE_FOR_ONE_PERK);
        assert_eq!(state(&campaign), PerkPurchaseState::Affordable);

        campaign.set_value(
            CampaignValue::Amulets,
            crate::pc_status::Perk::KeepMovingInCombat.cost(),
        );
        assert_eq!(state(&campaign), PerkPurchaseState::WouldSpendLastClover);

        campaign.set_value(CampaignValue::Amulets, 0);
        assert_eq!(state(&campaign), PerkPurchaseState::Unaffordable);
    }

    #[test]
    fn campaign_perk_rows_ignore_the_ransom() {
        let mut campaign = Campaign::default();
        campaign.characters.push(perk_row_character(&[]));
        let names = ["Robin".to_owned()];

        campaign.set_value(CampaignValue::Ransom, 100_000);
        campaign.set_value(CampaignValue::Amulets, 0);
        assert_eq!(
            campaign.perk_purchase_rows(&names)[0].state,
            PerkPurchaseState::Unaffordable,
            "perks are paid for in clovers, so a full purse must not buy one"
        );
    }

    // ── Nine-node skill tree (issue #122) ────────────────────────────
    mod skill_tree_contract {
        use super::*;
        use crate::campaign::skill_tree::{
            FLEET_FOOTED_SPEED_FACTOR, HARDY_BONUS_LIFE_POINTS, KEEN_EAR_LISTEN_RADIUS,
            SILENT_STEP_NOISE_MULTIPLIER, SkillEffect, SkillNode, SkillPurchaseState, SkillSet,
            TOTAL_TREE_COST, skill_purchase_state, skill_tree_rows,
        };

        fn owned(nodes: &[SkillNode]) -> SkillSet {
            let mut set = SkillSet::empty();
            for node in nodes {
                set.grant(*node);
            }
            set
        }

        #[test]
        fn tree_has_nine_nodes_in_three_tiers_with_the_designed_prices() {
            assert_eq!(SkillNode::ALL.len(), 9);
            let tier_counts = [1, 2, 3].map(|tier| {
                SkillNode::ALL
                    .iter()
                    .filter(|node| node.tier() == tier)
                    .count()
            });
            assert_eq!(tier_counts, [4, 4, 1]);
            for node in SkillNode::ALL {
                assert_eq!(node.cost(), if node.tier() == 1 { 1 } else { 2 });
            }
            assert_eq!(TOTAL_TREE_COST, 14);
        }

        #[test]
        fn prerequisites_are_exactly_the_ones_the_issue_names() {
            for node in SkillNode::ALL {
                if node.tier() != 3 {
                    assert!(
                        node.prerequisites().is_empty(),
                        "{node:?} has no authored prerequisite"
                    );
                }
            }
            assert_eq!(
                SkillNode::SteadyBlade.prerequisites(),
                &[
                    SkillNode::FightThrough,
                    SkillNode::CarefulBlade,
                    SkillNode::BurglarsKit,
                    SkillNode::LootTheKnockout,
                ]
            );
        }

        #[test]
        fn effects_are_player_visible_behaviour_not_raw_stat_increases() {
            assert_eq!(
                SkillNode::FleetFooted.effect(),
                SkillEffect::SpeedFactor(FLEET_FOOTED_SPEED_FACTOR)
            );
            assert_eq!(FLEET_FOOTED_SPEED_FACTOR, 1.25);
            assert_eq!(
                SkillNode::Hardy.effect(),
                SkillEffect::BonusLifePoints(HARDY_BONUS_LIFE_POINTS)
            );
            assert_eq!(HARDY_BONUS_LIFE_POINTS, 25);
            assert_eq!(
                SkillNode::SilentStep.effect(),
                SkillEffect::WalkNoiseMultiplier(SILENT_STEP_NOISE_MULTIPLIER)
            );
            assert_eq!(SILENT_STEP_NOISE_MULTIPLIER, 0.5);
            assert_eq!(
                SkillNode::KeenEar.effect(),
                SkillEffect::ListenRadius(KEEN_EAR_LISTEN_RADIUS)
            );
            assert_eq!(KEEN_EAR_LISTEN_RADIUS, 1050);
            assert_eq!(
                SkillNode::BurglarsKit.effect(),
                SkillEffect::LockpickAndClimb
            );
        }

        #[test]
        fn purchase_state_is_the_only_gate_for_affordability_ownership_and_prerequisites() {
            let node = SkillNode::SteadyBlade;
            let tier_two = owned(&[
                SkillNode::FightThrough,
                SkillNode::CarefulBlade,
                SkillNode::BurglarsKit,
                SkillNode::LootTheKnockout,
            ]);
            let owns = |set: SkillSet| move |candidate| set.has(candidate);

            assert_eq!(
                skill_purchase_state(node, 10, owns(SkillSet::empty())),
                SkillPurchaseState::PrerequisitesMissing,
                "a missing Tier-II prerequisite is not a clover problem"
            );
            let mut almost_all_two = tier_two;
            almost_all_two.grant(node);
            assert_eq!(
                skill_purchase_state(node, 10, owns(almost_all_two)),
                SkillPurchaseState::Owned
            );
            assert_eq!(
                skill_purchase_state(node, 10, owns(tier_two)),
                SkillPurchaseState::Affordable,
                "all four Tier-II nodes unlock the Tier-III node"
            );

            // Every other node is prerequisite-free; the money gates are the
            // same three the flat perks had.
            let free = SkillNode::FleetFooted;
            assert_eq!(
                skill_purchase_state(free, 2, owns(SkillSet::empty())),
                SkillPurchaseState::Affordable
            );
            assert_eq!(
                skill_purchase_state(free, 1, owns(SkillSet::empty())),
                SkillPurchaseState::WouldSpendLastClover
            );
            assert_eq!(
                skill_purchase_state(free, 0, owns(SkillSet::empty())),
                SkillPurchaseState::Unaffordable
            );
        }

        #[test]
        fn panel_rows_and_authoritative_purchase_use_one_rule() {
            let characters = [perk_row_character(&[])];
            let names = ["Robin".to_owned()];
            let mut campaign = Campaign::default();
            campaign.characters.push(perk_row_character(&[]));
            campaign.set_value(CampaignValue::Amulets, 3);

            let rows = skill_tree_rows(&characters, &names, 3);
            assert_eq!(rows.len(), 9);
            for row in &rows {
                let rule = skill_purchase_state(row.node, 3, |node| {
                    characters[row.character_idx as usize].has_skill(node)
                });
                assert_eq!(
                    row.state,
                    rule,
                    "panel and engine must agree on {}",
                    rows.len()
                );
                assert_eq!(row.cost, row.node.cost());
            }

            let fleet = rows
                .iter()
                .find(|row| row.node == SkillNode::FleetFooted)
                .expect("a Fleet-footed row");
            assert!(
                fleet.state.purchasable(),
                "the panel may only offer a row the engine accepts"
            );
            campaign.purchase_skill(0, SkillNode::FleetFooted).unwrap();
            assert_eq!(campaign.get_value(CampaignValue::Amulets), 2);
            assert!(campaign.characters[0].has_skill(SkillNode::FleetFooted));
            assert_eq!(
                campaign.purchase_skill(0, SkillNode::FleetFooted),
                Err(SkillPurchaseState::Owned)
            );

            let steady = rows
                .iter()
                .find(|row| row.node == SkillNode::SteadyBlade)
                .expect("a Steady Blade row");
            assert_eq!(steady.state, SkillPurchaseState::PrerequisitesMissing);
            assert_eq!(
                campaign.purchase_skill(0, SkillNode::SteadyBlade),
                Err(SkillPurchaseState::PrerequisitesMissing),
                "the engine must refuse what the panel marks locked"
            );
        }

        #[test]
        fn legacy_perk_flags_are_visible_as_skill_ownership() {
            let mut legacy = PcDescription::default();
            legacy.status.grant_perk(Perk::KeepMovingInCombat);
            legacy.status.grant_perk(Perk::AutoLoot);
            assert!(legacy.has_skill(SkillNode::FightThrough));
            assert!(legacy.has_skill(SkillNode::LootTheKnockout));
            assert!(!legacy.has_skill(SkillNode::FleetFooted));

            let mut modern = PcDescription::default();
            modern.grant_skill(SkillNode::FightThrough);
            assert!(modern.status.has_perk(Perk::KeepMovingInCombat));
            assert!(modern.has_skill(SkillNode::FightThrough));

            // A save written before the tree has no bitmask field at all; the
            // serde default plus the legacy flags still report its purchases.
            let without_field: PcDescription = serde_json::from_str(
                r#"{"character_profile_idx":null,"instanced":false,"status":{
                     "human_status":{"hand_to_hand":{"experience":0,"capacity":0},"bow":{"experience":0,"capacity":0}},
                     "life_points":100,"in_coma":false,"num_ales":0,"num_arrows":0,"num_apples":0,
                     "num_rations":0,"num_stones":0,"num_wasp_nests":0,"num_nets":0,"num_plants":0,
                     "num_purses":0,"name":"","name_override":null,
                     "keep_moving_in_combat":true,"auto_loot":false,
                     "no_friendly_fire_damage":false,"no_friendly_fire_knockback":false,
                     "beam_me_index_in_sherwood":-1}}"#,
            )
            .expect("a pre-tree campaign character still loads");
            assert!(without_field.has_skill(SkillNode::FightThrough));
            assert!(!without_field.has_skill(SkillNode::Hardy));
        }

        #[test]
        fn the_whole_tree_fits_the_story_economy_with_slack() {
            // The measured story corpus grants 18 clovers; the cap is 10 and
            // one clover must stay for the death save. Spend in three batches
            // that never exceed the cap and never empty the purse.
            const STORY_CLOVERS: [i32; 3] = [10, 4, 4];
            let mut campaign = Campaign::default();
            campaign.characters.push(perk_row_character(&[]));
            let mut earned = 0;
            for (batch, income) in STORY_CLOVERS.iter().enumerate() {
                earned += *income;
                let purse = campaign.get_value(CampaignValue::Amulets) + income;
                assert!(purse <= MAXIMUM_AMULETS_NUMBER);
                campaign.set_value(CampaignValue::Amulets, purse);
                let nodes: &[SkillNode] = match batch {
                    0 => &[
                        SkillNode::FleetFooted,
                        SkillNode::Hardy,
                        SkillNode::SilentStep,
                        SkillNode::KeenEar,
                    ],
                    1 => &[
                        SkillNode::FightThrough,
                        SkillNode::CarefulBlade,
                        SkillNode::BurglarsKit,
                        SkillNode::LootTheKnockout,
                    ],
                    _ => &[SkillNode::SteadyBlade],
                };
                for node in nodes {
                    campaign.purchase_skill(0, *node).unwrap();
                    assert!(campaign.get_value(CampaignValue::Amulets) >= 1);
                }
            }
            assert_eq!(earned, 18);
            assert_eq!(TOTAL_TREE_COST, 14);
            assert!(
                campaign.get_value(CampaignValue::Amulets) >= 3,
                "the full tree must leave the three clovers the issue requires"
            );
            for node in SkillNode::ALL {
                assert!(campaign.characters[0].has_skill(node));
            }
        }

        #[test]
        fn legacy_perk_rows_keep_their_price_from_the_tree_table() {
            for perk in Perk::ALL {
                assert_eq!(perk.cost(), SkillNode::from_perk(perk).cost());
            }
            let characters = [perk_row_character(&[])];
            let names = ["Robin".to_owned()];
            assert_eq!(
                perk_purchase_rows(&characters, &names, 3)[0].cost,
                SkillNode::from_perk(Perk::KeepMovingInCombat).cost(),
                "the legacy row shows the tree price, not the old flat one"
            );
        }
    }
}
