//! Frame-owned Sherwood campaign-map flow.
//!
//! The enum keeps each visual screen alive across outer mission frames.  The
//! driver remains in `mouse_input` because it owns the campaign mutations and
//! mission-selection commands produced when a screen completes.

use crate::campaign_map::CampaignMapModalState;
use crate::ingame_menu::{
    DebriefingModalState, PerksPanelModalState, YesNoModalState,
    mission_description::MissionDescriptionModalState,
};
use robin_engine::engine::ExternalAction;

pub(super) enum SherwoodCampaignFlow {
    Map(CampaignMapModalState),
    PseudoDebrief {
        state: DebriefingModalState,
    },
    MissionDescription {
        mission_index: usize,
        state: MissionDescriptionModalState,
        admitted_actions: Vec<ExternalAction>,
    },
    Confirmation {
        state: YesNoModalState,
        action: SherwoodConfirmationAction,
    },
    PerksPanel {
        state: PerksPanelModalState,
    },
}

impl SherwoodCampaignFlow {
    /// The published input-blocker name for this variant, mirroring the
    /// `mission_ui_owns_input` term that suppresses HUD collection while
    /// the flow is open. The driver reads this name instead of guessing a
    /// gesture (H39 mission 40: a bare `sherwood_flow` named neither the
    /// variant nor its dismissal key).
    pub(super) fn input_blocker_name(&self) -> &'static str {
        match self {
            SherwoodCampaignFlow::Map(_) => "campaign_map",
            SherwoodCampaignFlow::PseudoDebrief { .. } => "pseudo_debrief",
            SherwoodCampaignFlow::MissionDescription { .. } => "mission_description",
            SherwoodCampaignFlow::Confirmation { .. } => "confirmation",
            SherwoodCampaignFlow::PerksPanel { .. } => "perks_panel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SherwoodConfirmationAction {
    ReturnToMap,
    LeaveWonMission,
    StartMission { men_to_blazon: bool },
}
