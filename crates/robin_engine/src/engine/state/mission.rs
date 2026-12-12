use serde::{Deserialize, Serialize};

use crate::{
    achievement::MissionAchievementState,
    campaign::{Campaign, CampaignValue},
    diplomacy::DiplomacyState,
    element::EntityId,
    engine::{HostEffects, MissionState, SoundCommand},
    mission_stat::MissionStat,
    short_briefings::ShortBriefings,
};

/// Deterministic mission outcome, campaign, objective, and debriefing state.
///
/// `Domain` distinguishes this engine-owned state from the host-side
/// `robin_rs::MissionRuntime` lifecycle object.
#[derive(
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub(crate) struct MissionDomain {
    pub(crate) state: MissionState,
    pub(crate) cheat_used_flags: u32,
    pub(crate) short_briefings: ShortBriefings,
    pub(crate) mission_stat: MissionStat,
    /// Deterministic live achievement evidence and frozen successful result.
    /// Native save/replay versions must be bumped when this foundation is
    /// integrated with the other feature branches.
    pub(crate) achievements: MissionAchievementState,
    pub(crate) dead_pc: Option<EntityId>,
    pub(crate) diplomacy: DiplomacyState,
    pub(crate) campaign: Campaign,
}

impl MissionDomain {
    pub(crate) fn new(campaign: Campaign) -> Self {
        Self {
            state: MissionState::default(),
            cheat_used_flags: 0,
            short_briefings: ShortBriefings::default(),
            mission_stat: MissionStat::default(),
            achievements: MissionAchievementState::from_mission_start(),
            dead_pc: None,
            diplomacy: DiplomacyState::default(),
            campaign,
        }
    }

    pub(crate) fn campaign(&self) -> &Campaign {
        &self.campaign
    }

    pub(crate) fn campaign_mut(&mut self) -> &mut Campaign {
        &mut self.campaign
    }

    /// Mutate a campaign value with the usual addition side effects.
    /// In addition to the raw field write, RANSOM credits to the
    /// per-mission collected-money counter and (for positive deltas
    /// after the first frame) emits the `CashWon` jingle; SCORE credits
    /// to the per-mission added-score counter.  Other campaign values
    /// have no extra side effects.
    pub(crate) fn add_campaign_value(
        &mut self,
        side_effects: &mut HostEffects,
        frame_counter: u32,
        name: CampaignValue,
        amount: i32,
    ) {
        self.campaign.values[name] += amount;
        // Credit the mission-stat counters unconditionally for
        // RANSOM/SCORE — only the CashWon jingle is gated on
        // `amount > 0 && frame_counter > 0`.
        match name {
            CampaignValue::Ransom => {
                self.mission_stat.add_collected_money(amount);
                if amount > 0 && frame_counter > 0 {
                    side_effects
                        .sounds
                        .push(SoundCommand::Jingle(crate::sound::Jingle::CashWon));
                }
            }
            CampaignValue::Score => {
                self.mission_stat.add_score(amount);
            }
            _ => {}
        }
    }

    /// Campaign-only tail of a won mission's teardown, run after the
    /// entity/coma phases: soldier and score bonuses, post-mission peasant
    /// recruitment, and blazon consumption.
    pub(crate) fn apply_won_updates(
        &mut self,
        side_effects: &mut HostEffects,
        frame_counter: u32,
        sim: &crate::sim_rng::SimulationContext,
        profiles: &crate::profiles::ProfileManager,
        living: u32,
        dead: u32,
        tied_score: i32,
        difficulty: crate::player_profile::DifficultyLevel,
    ) {
        // The original game adds the counts from this exit-time NPC scan when quitting a mission
        // directly to the campaign. `mStat.ulTotalSoldierCount` is the
        // load-time mission total and is not a source for either delta.
        self.add_campaign_value(
            side_effects,
            frame_counter,
            CampaignValue::LivingSoldiers,
            living as i32,
        );
        self.add_campaign_value(
            side_effects,
            frame_counter,
            CampaignValue::DeadSoldiers,
            dead as i32,
        );

        self.add_campaign_value(
            side_effects,
            frame_counter,
            CampaignValue::Score,
            tied_score,
        );

        let idx = self
            .campaign
            .current_mission_idx
            .expect("quit-mission updates: current mission disappeared");
        let mission_type = self.campaign.missions[idx].profile(profiles).mission_type;
        if mission_type != crate::profiles::MissionType::Ambush {
            self.add_campaign_value(side_effects, frame_counter, CampaignValue::Score, 1000);
        }

        // The original game applies difficulty to recruitment only after the score updates
        // above. The application resolves that difficulty into the command,
        // so replay and multiplayer execution cannot consult ambient state.
        let recruited = self
            .campaign
            .recruit_post_mission_peasants(sim, living, dead, difficulty, profiles);
        self.mission_stat.new_peasant_count = recruited;
        tracing::info!("Post-mission warcrime recruitment: {recruited} new peasants");

        // Story rescues are win-time campaign data, not script reach: the
        // per-mission table names who a won mission adds to the gang
        // (S01 -> Stutely and the Paysans, S05 -> Lady Marianne, ...).
        // Applying it here — on the replicated won path every seat runs —
        // keeps a mission won without reaching its rescue script (the
        // harness's instant win, a scripted win) from stranding a later
        // mission that requires the rescued character (H39 mission 27,
        // obligatory H09 "Free Robin", requires profile 6 Lady
        // Marianne, recruited only by winning S05). The prerequisite
        // chain (H09 <- Emb09 <- S05) means she is always obtainable
        // before H09 is offered; a walk that surfaces her requirement
        // without her in the gang has taken a win path that skipped
        // the rescue. The console WIN cheat already applied
        // this table; the normal win path is where it belongs. It draws
        // no RNG, and a VIP already in the gang is skipped, so replays
        // and re-applications stay deterministic.
        let rescued = self
            .campaign
            .rescue_pcs_for_current_mission_win(profiles, difficulty);
        if rescued > 0 {
            tracing::info!("Post-mission rescue recruitment: {rescued} new gang member(s)");
        }

        self.campaign.consume_blazons_post_mission(profiles);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winning_a_rescue_mission_on_the_won_path_recruits_its_named_character() {
        // Shipped profile.cpf character order (indices 0..=9):
        // 0 RobinHood "Robin des bois", 1 RobinTown "Robin des bois",
        // 2 LittleJohn "Petit Jean", 3 Friar Tuck "Frere Tuck",
        // 4 Stuteley "Stutely", 5 WillScarlet "Will Ecarlate",
        // 6 LadyMarian "Lady Marianne", 7/8/9 peasants "Paysan A/B/C".
        // H39 mission 27 (obligatory H09 "Free Robin") requires profile
        // 6; its only recruitment path is the S05 win-rescue table.
        // Drive the replicated won path itself (`apply_won_updates`),
        // not the rescue helper directly: a helper-only test passed
        // even when the won path never called it (the H39 strand).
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
        let mut profiles = crate::profiles::ProfileManager::new();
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
            mission_type: crate::profiles::MissionType::Historical,
            ..Default::default()
        });
        let mut campaign = Campaign::new();
        let mission_index = campaign.missions.len();
        campaign.missions.push(crate::mission::Mission {
            profile_idx: Some(mission_index as u32),
            ..crate::mission::Mission::new()
        });
        campaign.current_mission_idx = Some(mission_index);
        assert!(
            !campaign.is_in_gang(crate::profiles::CharacterProfileIdx(6)),
            "Lady Marianne starts outside the gang"
        );

        let mut domain = MissionDomain::new(campaign);
        let mut effects = HostEffects::default();
        let sim = crate::sim_rng::SimulationContext::with_seed(1);
        domain.apply_won_updates(
            &mut effects,
            0,
            &sim,
            &profiles,
            0,
            0,
            0,
            crate::player_profile::DifficultyLevel::Medium,
        );

        assert!(
            domain
                .campaign
                .is_in_gang(crate::profiles::CharacterProfileIdx(6)),
            "the won path recruits Lady Marianne (profile 6) from S05"
        );
        let gang_count = domain
            .campaign
            .gang_indices
            .iter()
            .filter(|&&char_idx| {
                domain.campaign.characters[char_idx].character_profile_idx
                    == Some(crate::profiles::CharacterProfileIdx(6))
            })
            .count();
        assert_eq!(gang_count, 1, "exactly one Lady Marianne in the gang");

        // Re-applying the won path (rollback replay applies the same
        // command twice) must not duplicate her or panic.
        domain.apply_won_updates(
            &mut effects,
            1,
            &sim,
            &profiles,
            0,
            0,
            0,
            crate::player_profile::DifficultyLevel::Medium,
        );
        let gang_count = domain
            .campaign
            .gang_indices
            .iter()
            .filter(|&&char_idx| {
                domain.campaign.characters[char_idx].character_profile_idx
                    == Some(crate::profiles::CharacterProfileIdx(6))
            })
            .count();
        assert_eq!(
            gang_count, 1,
            "re-application must not duplicate the rescue"
        );
    }

    #[test]
    fn new_mission_domain_has_no_outcome_and_keeps_supplied_campaign() {
        let campaign = Campaign::default();
        let production_sectors = campaign.production_sectors.as_ptr();
        let mission = MissionDomain::new(campaign);

        assert!(!mission.state.mission_won);
        assert!(!mission.state.quit_won);
        assert!(!mission.state.quit_lost);
        assert!(!mission.state.quit_interrupted);
        assert_eq!(mission.cheat_used_flags, 0);
        assert_eq!(mission.short_briefings.count(true), 0);
        assert_eq!(mission.short_briefings.count(false), 0);
        assert_eq!(mission.mission_stat, MissionStat::default());
        assert_eq!(
            mission.achievements.tracking_provenance(),
            crate::achievement::AchievementTrackingProvenance::MissionStart
        );
        assert!(mission.dead_pc.is_none());
        assert_eq!(
            mission.campaign.production_sectors.as_ptr(),
            production_sectors
        );
    }
}
