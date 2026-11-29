//! Campaign map screen — picks a mission and returns it.
//!
//! Frame-polled campaign map and history views. Their owners keep advancing
//! the outer event loop while these views wait for a selection.

use crate::campaign_progress::{
    CampaignProgressGraph, ExhibitGridNavigator, MissionAvailability, MissionKind,
    MissionProgressState, WorldHallLayout, WorldHallWalker,
};
use crate::gfx_types::{GameEvent, Keycode};
use crate::host::ApplicationContext;
use crate::host::ViewportState;
use crate::ingame_menu::blazon_set;
use crate::ingame_menu::layout::{self, MenuTransform, TextAlign};
use crate::ingame_menu::resources::{IngameMenuResources, MenuSurface};
use crate::ingame_menu::widget_bridge::{self, ModalCursor, ModalInputState};
use crate::localization::PortTextKey;
use crate::menu::{CampaignMapState, LOCATION_POSITIONS, mission_location_from_index};
use crate::native_font::{self, Font};
use crate::renderer::Renderer;
use crate::scroll_view::ScrollView;
use crate::ui::{UiMsg, UiState};
use crate::ui_screens::MissionDescriptionScreen;
use crate::widget::FrameWnd;
use robin_assets::resource_manager::ResourceManager;
use robin_assets::shipping_datadir as assets_shipping_datadir;
use robin_engine::campaign::Campaign;
use robin_engine::coordinates as engine_coordinates;
use robin_engine::coordinates::ScreenBBox;
use robin_engine::gameplay_config::CampaignPresentationMode;
use robin_engine::profiles as engine_profiles;
use robin_engine::profiles::MissionLocation;
use robin_engine::resource_ids;
use robin_engine::widget_state as engine_widget_state;

const MAP_W: i32 = 640;
const MAP_H: i32 = 480;
/// Viewport carved out of the 1024×768 campaign canvas for the walkable hall.
const HALL_VIEW_W: i32 = 960;
const HALL_VIEW_H: i32 = 520;
const HALL_ORIGIN_X: i32 = 32;
const HALL_ORIGIN_Y: i32 = 176;
const HALL_UP: u8 = 1;
const HALL_DOWN: u8 = 2;
const HALL_LEFT: u8 = 4;
const HALL_RIGHT: u8 = 8;
const CLOSE_WIDGET_ID: u32 = 10_000;
const MAP_BACKGROUND_WIDGET_ID: u32 = 10_001;
const STATUS_WIDGET_ID: u32 = 10_002;
const SHORT_DESC_BG_WIDGET_ID: u32 = 10_003;
const SHORT_DESC_LIFETIME_WIDGET_ID: u32 = 10_004;
const SHORT_DESC_TEXT_WIDGET_ID: u32 = 10_005;
const ATTACK_WIDGET_ID_BASE: u32 = 10_100;
const FLAG_WIDGET_ID_BASE: u32 = 10_200;
const BLAZON_WIDGET_ID_BASE: u32 = 10_300;

const LOCATION_RESOURCE_IDS: [i32; 10] = [
    0,
    resource_ids::RHID_CROSS_1,
    resource_ids::RHID_CROSS_2,
    resource_ids::RHID_CROSS_3,
    resource_ids::RHID_DERBY,
    resource_ids::RHID_LEICESTER,
    resource_ids::RHID_LINCOLN,
    resource_ids::RHID_NOTTINGHAM,
    0,
    resource_ids::RHID_YORK,
];

const ATTACK_RESOURCE_IDS: [i32; 10] = [
    resource_ids::RHID_ATTACK_0,
    resource_ids::RHID_ATTACK_1,
    resource_ids::RHID_ATTACK_2,
    resource_ids::RHID_ATTACK_3,
    resource_ids::RHID_ATTACK_4,
    resource_ids::RHID_ATTACK_5,
    resource_ids::RHID_ATTACK_6,
    resource_ids::RHID_ATTACK_7,
    resource_ids::RHID_ATTACK_8,
    resource_ids::RHID_ATTACK_9,
];

const BLAZON_POSITIONS: [(i32, i32); 10] = [
    (0, 0),
    (220, 178),
    (246, 331),
    (355, 170),
    (102, 260),
    (443, 369),
    (474, 106),
    (349, 299),
    (0, 0),
    (171, 89),
];

const FLAG_POSITIONS: [(i32, i32); 10] = [
    (0, 0),
    (0, 0),
    (0, 0),
    (0, 0),
    (109, 176),
    (452, 316),
    (486, 33),
    (319, 217),
    (0, 0),
    (173, 33),
];

const ATTACK_POSITIONS: [(i32, i32); 10] = [
    (0, 0),
    (144, 173),
    (493, 159),
    (255, 26),
    (141, 322),
    (65, 106),
    (77, 24),
    (250, 123),
    (179, 115),
    (0, 0),
];

/// What the player chose from the campaign map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CampaignMapChoice {
    SelectMission(usize),
    PseudoDebriefTimer,
    Quit,
    /// A reshow was requested while the modal was open (e.g. from the
    /// in-game menu's options-resolution-change path), so the campaign
    /// map needs to be torn down and re-opened at the new size.  The
    /// caller should leave `campaign_map_active = true` and re-enter
    /// `show_campaign_map` on the next frame.
    Redisplay,
}

/// One snapshot of every port-owned sentence the campaign manager draws.
/// Resolving once per entry avoids locale lookups inside the render loop and
/// keeps the active language consistent across a whole frame.
#[derive(Debug, Clone, Copy)]
struct CampaignLabels {
    title: &'static str,
    campaign_tab: &'static str,
    hall_tab: &'static str,
    achievements_tab: &'static str,
    details_tab: &'static str,
    walk_tab: &'static str,
    back: &'static str,
    previous: &'static str,
    next: &'static str,
    inspect: &'static str,
    details: &'static str,
    leaderboard: &'static str,
    full_board: &'static str,
    hint_details: &'static str,
    hint_achievements: &'static str,
    hint_gallery: &'static str,
    hint_tree: &'static str,
    locked: &'static str,
    available: &'static str,
    in_progress: &'static str,
    completed: &'static str,
    lost: &'static str,
    expired: &'static str,
    ready: &'static str,
    completed_replay: &'static str,
    kind_story: &'static str,
    kind_optional: &'static str,
    kind_ambush: &'static str,
    kind_training: &'static str,
    kind_event: &'static str,
    kind_epilogue: &'static str,
    kind_archived: &'static str,
    kind_event_short: &'static str,
    kind_unplayed: &'static str,
    all_attempts: &'static str,
    wins: &'static str,
    current_campaign: &'static str,
    attempts: &'static str,
    best: &'static str,
    score: &'static str,
    date_unknown: &'static str,
    time_unknown: &'static str,
    history_campaign: &'static str,
    history_practice: &'static str,
    no_recording: &'static str,
    submitted: &'static str,
    not_submitted: &'static str,
    see_status: &'static str,
    no_plays: &'static str,
    offered_here: &'static str,
    entry_requirements: &'static str,
    mission_briefing: &'static str,
    briefing_missing: &'static str,
    no_description: &'static str,
    no_missions: &'static str,
    browse_only: &'static str,
    practice_replay: &'static str,
    inspect_mission: &'static str,
    view_details: &'static str,
    earned: &'static str,
    not_earned: &'static str,
    hall_walk_hint: &'static str,
    hall_near: &'static str,
    hall_enter: &'static str,
    hall_exit: &'static str,
    hall_no_exhibits: &'static str,
}

fn localized(context: &ApplicationContext, key: PortTextKey) -> &'static str {
    match context.port_text(key) {
        Ok(text) => text,
        Err(error) => {
            // A missing localization service is a host failure, not a reason
            // to invent text. The catalogue's English row is the documented
            // fallback for every locale, including an uninitialised one.
            tracing::debug!("campaign manager using English fallback: {error}");
            crate::localization::port_text(None, key)
        }
    }
}

macro_rules! campaign_labels {
    ($resolve:expr; $($field:ident => $key:ident),+ $(,)?) => {
        Self { $($field: $resolve(PortTextKey::$key)),+ }
    };
}

impl CampaignLabels {
    fn from_context(context: &ApplicationContext) -> Self {
        let resolve = |key| localized(context, key);
        campaign_labels!(resolve;
            title => CampaignManagerTitle,
            campaign_tab => CampaignTab,
            hall_tab => HallOfDeedsTab,
            achievements_tab => AchievementsTab,
            details_tab => MissionDetailsTab,
            walk_tab => WalkableHallTab,
            back => BackButton,
            previous => PreviousButton,
            next => NextButton,
            inspect => InspectButton,
            details => DetailsButton,
            leaderboard => LeaderboardButton,
            full_board => FullCampaignBoardButton,
            hint_details => CampaignHintDetails,
            hint_achievements => CampaignHintAchievements,
            hint_gallery => CampaignHintGallery,
            hint_tree => CampaignHintTree,
            locked => StatusLocked,
            available => StatusAvailable,
            in_progress => StatusInProgress,
            completed => StatusCompleted,
            lost => StatusLost,
            expired => StatusExpired,
            ready => AvailabilityReady,
            completed_replay => AvailabilityCompletedReplay,
            kind_story => KindStory,
            kind_optional => KindOptional,
            kind_ambush => KindAmbush,
            kind_training => KindTraining,
            kind_event => KindCampaignEvent,
            kind_epilogue => KindEpilogue,
            kind_archived => KindArchived,
            kind_event_short => KindEvent,
            kind_unplayed => KindUnplayed,
            all_attempts => HistoryAllAttempts,
            wins => HistoryWins,
            current_campaign => HistoryCurrentCampaign,
            attempts => HistoryAttempts,
            best => HistoryBest,
            score => HistoryScore,
            date_unknown => HistoryDateUnknown,
            time_unknown => HistoryTimeUnknown,
            history_campaign => HistoryKindCampaign,
            history_practice => HistoryKindPractice,
            no_recording => HistoryNoRecording,
            submitted => HistorySubmitted,
            not_submitted => HistoryNotSubmitted,
            see_status => HistorySeeStatus,
            no_plays => HistoryNoPlays,
            offered_here => HistoryOfferedHere,
            entry_requirements => HistoryEntryRequirements,
            mission_briefing => HistoryMissionBriefing,
            briefing_missing => HistoryBriefingMissing,
            no_description => SummaryNoDescription,
            no_missions => SummaryNoMissions,
            browse_only => SummaryBrowseOnly,
            practice_replay => SummaryPracticeReplay,
            inspect_mission => SummaryInspectMission,
            view_details => SummaryViewDetails,
            earned => SummaryEarned,
            not_earned => SummaryNotEarned,
            hall_walk_hint => HallWalkHint,
            hall_near => HallNearExhibit,
            hall_enter => HallEnterHint,
            hall_exit => HallExitHint,
            hall_no_exhibits => HallNoExhibits,
        )
    }

    #[cfg(test)]
    fn english() -> Self {
        let resolve = |key| crate::localization::port_text(None, key);
        campaign_labels!(resolve;
            title => CampaignManagerTitle,
            campaign_tab => CampaignTab,
            hall_tab => HallOfDeedsTab,
            achievements_tab => AchievementsTab,
            details_tab => MissionDetailsTab,
            walk_tab => WalkableHallTab,
            back => BackButton,
            previous => PreviousButton,
            next => NextButton,
            inspect => InspectButton,
            details => DetailsButton,
            leaderboard => LeaderboardButton,
            full_board => FullCampaignBoardButton,
            hint_details => CampaignHintDetails,
            hint_achievements => CampaignHintAchievements,
            hint_gallery => CampaignHintGallery,
            hint_tree => CampaignHintTree,
            locked => StatusLocked,
            available => StatusAvailable,
            in_progress => StatusInProgress,
            completed => StatusCompleted,
            lost => StatusLost,
            expired => StatusExpired,
            ready => AvailabilityReady,
            completed_replay => AvailabilityCompletedReplay,
            kind_story => KindStory,
            kind_optional => KindOptional,
            kind_ambush => KindAmbush,
            kind_training => KindTraining,
            kind_event => KindCampaignEvent,
            kind_epilogue => KindEpilogue,
            kind_archived => KindArchived,
            kind_event_short => KindEvent,
            kind_unplayed => KindUnplayed,
            all_attempts => HistoryAllAttempts,
            wins => HistoryWins,
            current_campaign => HistoryCurrentCampaign,
            attempts => HistoryAttempts,
            best => HistoryBest,
            score => HistoryScore,
            date_unknown => HistoryDateUnknown,
            time_unknown => HistoryTimeUnknown,
            history_campaign => HistoryKindCampaign,
            history_practice => HistoryKindPractice,
            no_recording => HistoryNoRecording,
            submitted => HistorySubmitted,
            not_submitted => HistoryNotSubmitted,
            see_status => HistorySeeStatus,
            no_plays => HistoryNoPlays,
            offered_here => HistoryOfferedHere,
            entry_requirements => HistoryEntryRequirements,
            mission_briefing => HistoryMissionBriefing,
            briefing_missing => HistoryBriefingMissing,
            no_description => SummaryNoDescription,
            no_missions => SummaryNoMissions,
            browse_only => SummaryBrowseOnly,
            practice_replay => SummaryPracticeReplay,
            inspect_mission => SummaryInspectMission,
            view_details => SummaryViewDetails,
            earned => SummaryEarned,
            not_earned => SummaryNotEarned,
            hall_walk_hint => HallWalkHint,
            hall_near => HallNearExhibit,
            hall_enter => HallEnterHint,
            hall_exit => HallExitHint,
            hall_no_exhibits => HallNoExhibits,
        )
    }

    fn status(&self, state: MissionProgressState) -> &'static str {
        match state {
            MissionProgressState::Locked => self.locked,
            MissionProgressState::Available => self.available,
            MissionProgressState::InProgress => self.in_progress,
            MissionProgressState::Completed => self.completed,
            MissionProgressState::Lost => self.lost,
            MissionProgressState::Expired => self.expired,
        }
    }

    fn kind(&self, kind: MissionKind) -> &'static str {
        match kind {
            MissionKind::Story => self.kind_story,
            MissionKind::Optional => self.kind_optional,
            MissionKind::Ambush => self.kind_ambush,
            MissionKind::Training => self.kind_training,
            MissionKind::CampaignEvent => self.kind_event,
            MissionKind::Epilogue => self.kind_epilogue,
            MissionKind::Unavailable => self.kind_archived,
        }
    }
}

#[derive(Debug, Clone)]
struct CampaignMapItem {
    loc_idx: usize,
    mission_idx: usize,
    location: MissionLocation,
    name: String,
    description: String,
    remaining_lifetime: u32,
    show_blazons: bool,
    achievement_badges: Vec<crate::achievement_hud::AchievementBadgePresentation>,
    /// Whether this pin's mission can be started, replayed or not at all.
    /// Derived once from campaign state; every start path reads it.
    availability: MissionAvailability,
    /// Whether the mission's availability window is about to expire.
    blinking: bool,
}

#[derive(Default)]
struct CampaignMapAssets {
    scrollbar: [Option<MenuSurface>; 6],
    background: Option<MenuSurface>,
    locations: [Option<MenuSurface>; 10],
    mini_blazon: Option<MenuSurface>,
    maxi_blazon: Option<MenuSurface>,
    flag: Option<MenuSurface>,
    attacks: [Option<MenuSurface>; ATTACK_RESOURCE_IDS.len()],
    close: Option<MenuSurface>,
    tooltip_bg: Option<MenuSurface>,
    lifetime: [Option<MenuSurface>; 5],
    font: Option<Font>,
    progress_font: Option<Font>,
    progress_title_font: Option<Font>,
}

struct ShortMissionDescriptionWindow {
    frame: FrameWnd,
    x: i32,
    y: i32,
    blazons: Option<engine_widget_state::blazon_set::BlazonSetState>,
}

impl CampaignMapAssets {
    fn load(
        renderer: &mut Renderer,
        resources: Option<&mut IngameMenuResources>,
        files: &robin_engine::sbfile::SbFileSystem,
    ) -> Self {
        let mut assets = if let Some(resources) = resources {
            Self {
                scrollbar: resources.list_scrollbar,
                background: resources.default_picture(renderer, resource_ids::RHID_CAMPAIGN_MAP),
                locations: std::array::from_fn(|i| {
                    let id = LOCATION_RESOURCE_IDS[i];
                    (id != 0)
                        .then(|| resources.default_picture(renderer, id))
                        .flatten()
                }),
                mini_blazon: resources.default_picture(renderer, resource_ids::RHID_MINI_BLAZON),
                maxi_blazon: resources.default_picture(renderer, resource_ids::RHID_MAXI_BLAZON),
                flag: resources.default_picture(renderer, resource_ids::RHID_RICHARD_FLAG),
                close: resources.default_picture(renderer, resource_ids::RHID_CAMPAIGN_MAP_CLOSE),
                tooltip_bg: resources
                    .default_picture(renderer, resource_ids::RHID_SHORT_MISSION_DESCRIPTION),
                lifetime: std::array::from_fn(|i| {
                    resources.default_picture_sub(renderer, resource_ids::RHID_MISSION_LIFETIME, i)
                }),
                attacks: ATTACK_RESOURCE_IDS.map(|id| resources.default_picture(renderer, id)),
                ..Self::default()
            }
        } else {
            Self::default()
        };
        let config = native_font::load_font_config(files)
            .unwrap_or_else(|error| panic!("campaign font configuration unavailable: {error}"));
        assets.font = match native_font::load_font_by_name_for_locale(&config, "Default", files) {
            Ok(font) => Some(font),
            Err(error) => {
                tracing::warn!("Optional classic campaign font unavailable: {error}");
                None
            }
        };
        let required_font = |key| {
            Some(
                native_font::load_font_by_name_for_locale(&config, key, files)
                    .unwrap_or_else(|error| panic!("campaign font {key} unavailable: {error}")),
            )
        };
        assets.progress_font = required_font("MenuButtonEnabled");
        assets.progress_title_font = required_font("MissionTitle");
        assets
    }
}

/// Persistent campaign-map presentation state.
///
/// The mission driver owns this value and advances it once per outer frame.
/// Keeping the event loop outside the modal lets network ingress, replay, and
/// HTTP automation continue to run while the map is open.
pub(crate) struct CampaignMapModalState {
    items: Vec<CampaignMapItem>,
    assets: CampaignMapAssets,
    frame: FrameWnd,
    graph: CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    exhibit_grid: ExhibitGridNavigator,
    input: ModalInputState,
    pseudo_debrief_started_at_ms: Option<u32>,
    selected_classic: usize,
    selected_progress: usize,
    show_achievement_badges: bool,
    achievement_overview: bool,
    details_open: bool,
    scroll_views: [ScrollView; 5],
    selected_play: usize,
    replay_status: String,
    /// Port-owned sentences for one frame, resolved through the active locale.
    labels: CampaignLabels,
    /// The walkable world-space Hall is a client presentation mode. The
    /// modal exhibit grid remains the default and keeps its original keys.
    walkable_hall: bool,
    hall_layout: WorldHallLayout,
    hall_walker: WorldHallWalker,
    /// Bit 0 up, 1 down, 2 left, 3 right. Held keys move the visitor between
    /// frames, so walking is continuous rather than one cell per key press.
    hall_held: u8,
    hall_last_tick_ms: u32,
    #[cfg(not(target_arch = "wasm32"))]
    registration: Option<crate::leaderboard_registration::RegistrationHandle>,
    /// Only native builds poll leaderboard submissions from the campaign map.
    #[cfg(not(target_arch = "wasm32"))]
    application: ApplicationContext,
    mission_basenames: std::collections::HashMap<u32, String>,
    recording_index: std::sync::Arc<crate::mission_replays::RecordingIndex>,
    lifetime_totals: robin_engine::campaign_history::CampaignHistoryTotals,
    lifetime_achievements: robin_engine::achievement::AchievementAggregationSummary,
}

impl CampaignMapModalState {
    pub(crate) fn new(
        application_context: &ApplicationContext,
        renderer: &mut Renderer,
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
        campaign_map: &CampaignMapState,
        menu_resources: Option<&mut IngameMenuResources>,
        text_resources: &mut ResourceManager,
        shipping: Option<&assets_shipping_datadir::ShippingDatadir>,
        pseudo_debrief_pending: bool,
        presentation: CampaignPresentationMode,
        show_achievement_badges: bool,
        lifetime_history: &robin_engine::campaign_history::ProfileCampaignHistory,
    ) -> Self {
        let items = campaign_map_items(campaign, profiles, Some(lifetime_history), |profile| {
            let name =
                application_context.localized_mission_name(profile.id, &profile.mission_name);
            let descriptors = crate::mission_descriptors::for_presentation(
                application_context,
                shipping,
                profile.id,
            );
            let description =
                MissionDescriptionScreen::get_mission_text(descriptors.as_ref(), text_resources, 1);
            (name, description)
        });
        if items.is_empty() {
            tracing::warn!("No missions on campaign map — this shouldn't happen");
        }

        tracing::info!("Campaign map open ({} missions)", items.len());
        for (i, item) in items.iter().enumerate() {
            tracing::info!(
                "  [{i}] {:?}: {} ({})",
                item.location,
                item.name,
                item.availability.label()
            );
        }

        let assets = CampaignMapAssets::load(
            renderer,
            menu_resources,
            application_context
                .preparation_files()
                .expect("campaign-map presentation requires prepared resources"),
        );
        let frame = build_campaign_frame(&items, campaign_map, &assets);
        let mut graph = CampaignProgressGraph::build(campaign, profiles, Some(lifetime_history));
        for node in &mut graph.nodes {
            node.name = application_context.localized_mission_name(node.mission_id, &node.name);
        }
        load_campaign_descriptions(application_context, &mut graph, text_resources, shipping);
        if presentation != CampaignPresentationMode::ClassicMap && graph.nodes.is_empty() {
            tracing::warn!("Campaign history presentation has no non-Sherwood missions");
        }
        let recording_index = application_context.recording_index().clone();
        load_recording_links(&recording_index, &mut graph);
        if let Err(error) = recording_index.refresh_index() {
            tracing::warn!("Cannot refresh recording index: {error}");
        }
        let selected_progress = graph.first_selectable().unwrap_or(0);
        let selected_classic = items
            .iter()
            .position(|item| item.availability == MissionAvailability::Ready)
            .unwrap_or(0);
        let exhibit_grid = ExhibitGridNavigator::new(graph.nodes.len(), selected_progress);
        let pseudo_debrief_started_at_ms =
            pseudo_debrief_pending.then(crate::window::process_uptime_ms);
        Self {
            items,
            scroll_views: campaign_scroll_views(&assets),
            assets,
            frame,
            hall_layout: WorldHallLayout::new(graph.nodes.len()),
            hall_walker: WorldHallWalker::at(WorldHallLayout::new(graph.nodes.len()).entrance),
            graph,
            presentation,
            exhibit_grid,
            input: ModalInputState::new(),
            pseudo_debrief_started_at_ms,
            selected_classic,
            selected_progress,
            show_achievement_badges,
            achievement_overview: false,
            details_open: false,
            selected_play: 0,
            replay_status: String::new(),
            labels: CampaignLabels::from_context(application_context),
            walkable_hall: false,
            hall_held: 0,
            hall_last_tick_ms: crate::window::process_uptime_ms(),
            #[cfg(not(target_arch = "wasm32"))]
            registration: None,
            #[cfg(not(target_arch = "wasm32"))]
            application: application_context.clone(),
            mission_basenames: profiles
                .missions
                .iter()
                .map(|p| (p.id, p.mission_filename.clone()))
                .collect(),
            recording_index,
            lifetime_totals: lifetime_history.totals(),
            lifetime_achievements: lifetime_history.achievement_aggregation(),
        }
    }

    /// A local, read-only view, with no campaign-map flags or mission timers.
    pub(crate) fn new_browser(
        application_context: &ApplicationContext,
        renderer: &mut Renderer,
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
        resources: &mut IngameMenuResources,
    ) -> Self {
        // Build owned history presentation data under the profile read lock;
        // localization, resource loading, and rendering happen after it is released.
        let (view_config, mut graph, lifetime_totals, lifetime_achievements) = application_context
            .with_active_profile(|profile| {
                (
                    profile.gameplay_config,
                    CampaignProgressGraph::build(
                        campaign,
                        profiles,
                        Some(&profile.campaign_history),
                    ),
                    profile.campaign_history.totals(),
                    profile.campaign_history.achievement_aggregation(),
                )
            })
            .expect("campaign manager requires an active profile");
        for node in &mut graph.nodes {
            node.name = application_context.localized_mission_name(node.mission_id, &node.name);
        }
        let mut text_resources = ResourceManager::with_files(
            application_context
                .preparation_files()
                .expect("campaign descriptions require prepared resources")
                .clone(),
        );
        let shipping = application_context
            .shipping()
            .expect("campaign descriptions require application services");
        match text_resources.attach_or_from_shipping("Data/Text/Level.res", shipping) {
            Ok(()) => load_campaign_descriptions(
                application_context,
                &mut graph,
                &mut text_resources,
                shipping,
            ),
            Err(error) => tracing::warn!("Campaign mission descriptions unavailable: {error}"),
        }
        let recording_index = application_context.recording_index().clone();
        load_recording_links(&recording_index, &mut graph);
        if let Err(error) = recording_index.refresh_index() {
            tracing::warn!("Cannot refresh recording index: {error}");
        }
        let selected_progress = graph.first_selectable().unwrap_or(0);
        let assets = CampaignMapAssets::load(
            renderer,
            Some(resources),
            application_context
                .preparation_files()
                .expect("campaign manager requires prepared resources"),
        );
        Self {
            items: Vec::new(),
            scroll_views: campaign_scroll_views(&assets),
            assets,
            frame: FrameWnd::default(),
            exhibit_grid: ExhibitGridNavigator::new(graph.nodes.len(), selected_progress),
            hall_layout: WorldHallLayout::new(graph.nodes.len()),
            hall_walker: WorldHallWalker::at(WorldHallLayout::new(graph.nodes.len()).entrance),
            graph,
            presentation: match view_config.campaign_presentation {
                CampaignPresentationMode::ClassicMap => CampaignPresentationMode::ProgressTree,
                mode => mode,
            },
            input: ModalInputState::new(),
            pseudo_debrief_started_at_ms: None,
            selected_classic: 0,
            selected_progress,
            show_achievement_badges: view_config.show_achievement_badges,
            achievement_overview: false,
            details_open: false,
            selected_play: 0,
            replay_status: String::new(),
            labels: CampaignLabels::from_context(application_context),
            walkable_hall: false,
            hall_held: 0,
            hall_last_tick_ms: crate::window::process_uptime_ms(),
            #[cfg(not(target_arch = "wasm32"))]
            registration: None,
            #[cfg(not(target_arch = "wasm32"))]
            application: application_context.clone(),
            mission_basenames: profiles
                .missions
                .iter()
                .map(|p| (p.id, p.mission_filename.clone()))
                .collect(),
            recording_index,
            lifetime_totals,
            lifetime_achievements,
        }
    }

    /// Returns whether the application should exit when the browser closes.
    pub(crate) fn tick_browser(
        &mut self,
        window: &mut crate::window::GameWindow,
        renderer: &mut Renderer,
        cursor: Option<&ModalCursor<'_>>,
    ) -> Option<bool> {
        let (events, _) = layout::poll_events_with_transform(window, renderer);
        let transform = progress_transform(
            renderer.screen_width() as i32,
            renderer.screen_height() as i32,
        );
        let exit_requested = events.iter().any(|event| matches!(event, GameEvent::Quit));
        let choice = self.handle_events(events, transform, true);
        self.advance_hall();
        layout::enter_modal_gpu_phase(renderer);
        if self.walkable_hall {
            render_walkable_hall(
                renderer,
                transform,
                &self.graph,
                &self.assets,
                self.progress_view(true),
                &self.labels,
                &self.hall_layout,
                self.hall_walker,
                self.hall_camera(),
            );
        } else {
            render_campaign_progress(
                renderer,
                transform,
                &self.graph,
                &self.assets,
                ProgressViewState {
                    selected: self.selected_progress,
                    presentation: self.presentation,
                    show_achievement_badges: self.show_achievement_badges,
                    lifetime_totals: self.lifetime_totals,
                    browsing: true,
                    achievement_overview: self.achievement_overview,
                    details_scroll: self.details_offset(),
                    history_scroll: self.scroll_views[HISTORY_VIEW].offset(),
                    selected_play: self.selected_play,
                },
                &self.labels,
                &self.replay_status,
                Some(&self.scroll_views),
                Some(&self.recording_index),
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.draw_registration(renderer, transform);
        if let Some(cursor) = cursor {
            cursor.draw(renderer, &self.input);
        }
        renderer.present();
        choice.map(|choice| {
            assert!(
                matches!(choice, CampaignMapChoice::Quit),
                "campaign browser cannot launch missions"
            );
            exit_requested
        })
    }

    pub(crate) fn tick(
        &mut self,
        window: &mut crate::window::GameWindow,
        renderer: &mut Renderer,
        game: &mut crate::game::Game,
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
        menu_resources: Option<&IngameMenuResources>,
        cursor: Option<ModalCursor<'_>>,
    ) -> Option<CampaignMapChoice> {
        if game.take_campaign_map_redisplay() {
            return Some(CampaignMapChoice::Redisplay);
        }
        if self.presentation != CampaignPresentationMode::ClassicMap && self.graph.nodes.is_empty()
        {
            return Some(CampaignMapChoice::Quit);
        }

        let (events, transform) = layout::poll_events_with_transform(window, renderer);
        let input_transform = if self.presentation == CampaignPresentationMode::ClassicMap {
            transform
        } else {
            progress_transform(
                renderer.screen_width() as i32,
                renderer.screen_height() as i32,
            )
        };
        let final_choice = self.handle_events(events, input_transform, false);
        self.advance_hall();
        let transform = if self.presentation == CampaignPresentationMode::ClassicMap {
            transform
        } else {
            progress_transform(
                renderer.screen_width() as i32,
                renderer.screen_height() as i32,
            )
        };

        layout::enter_modal_gpu_phase(renderer);
        match self.presentation {
            CampaignPresentationMode::ClassicMap => render_campaign_map(
                renderer,
                transform,
                campaign,
                profiles,
                menu_resources,
                self,
            ),
            CampaignPresentationMode::ProgressTree | CampaignPresentationMode::SherwoodMuseum => {
                if self.walkable_hall {
                    render_walkable_hall(
                        renderer,
                        transform,
                        &self.graph,
                        &self.assets,
                        self.progress_view(false),
                        &self.labels,
                        &self.hall_layout,
                        self.hall_walker,
                        self.hall_camera(),
                    );
                } else {
                    render_campaign_progress(
                        renderer,
                        transform,
                        &self.graph,
                        &self.assets,
                        ProgressViewState {
                            selected: self.selected_progress,
                            presentation: self.presentation,
                            show_achievement_badges: self.show_achievement_badges,
                            lifetime_totals: self.lifetime_totals,
                            browsing: false,
                            achievement_overview: self.achievement_overview,
                            details_scroll: self.details_offset(),
                            history_scroll: self.scroll_views[HISTORY_VIEW].offset(),
                            selected_play: self.selected_play,
                        },
                        &self.labels,
                        &self.replay_status,
                        Some(&self.scroll_views),
                        Some(&self.recording_index),
                    )
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.draw_registration(renderer, transform);
        if let Some(cursor) = &cursor {
            cursor.draw(renderer, &self.input);
        }
        renderer.present();

        if final_choice.is_some() {
            return final_choice;
        }
        self.pseudo_debrief_due(crate::window::process_uptime_ms())
            .then_some(CampaignMapChoice::PseudoDebriefTimer)
    }

    fn pseudo_debrief_due(&self, now_ms: u32) -> bool {
        self.pseudo_debrief_started_at_ms
            .is_some_and(|start| now_ms.wrapping_sub(start) >= 500)
    }

    fn hall_camera(&self) -> ViewportState {
        ViewportState::for_presentation_world(
            engine_coordinates::ScreenSize::new(HALL_VIEW_W as f32, HALL_VIEW_H as f32),
            self.hall_layout.size,
            self.hall_walker.position,
            0.9,
        )
    }

    /// Advance the visitor using host elapsed time. This is presentation
    /// state only: no campaign value, reward, or simulation frame changes.
    fn advance_hall(&mut self) {
        let now = crate::window::process_uptime_ms();
        let elapsed = now.wrapping_sub(self.hall_last_tick_ms).min(100);
        self.hall_last_tick_ms = now;
        if !self.walkable_hall {
            return;
        }
        let dx = f32::from((self.hall_held & HALL_RIGHT != 0) as u8)
            - f32::from((self.hall_held & HALL_LEFT != 0) as u8);
        let dy = f32::from((self.hall_held & HALL_DOWN != 0) as u8)
            - f32::from((self.hall_held & HALL_UP != 0) as u8);
        self.hall_walker
            .advance(dx, dy, elapsed, self.hall_layout.size);
    }

    fn enter_hall(&mut self) {
        if self.graph.nodes.is_empty() {
            return;
        }
        self.walkable_hall = true;
        self.details_open = false;
        self.achievement_overview = false;
        self.replay_status.clear();
        self.hall_held = 0;
        self.hall_last_tick_ms = crate::window::process_uptime_ms();
    }

    fn leave_hall(&mut self) {
        self.walkable_hall = false;
        self.hall_held = 0;
    }

    fn open_nearby_exhibit(&mut self) -> bool {
        let Some(index) = self
            .hall_layout
            .exhibit_at(self.hall_walker.position)
            .filter(|index| *index < self.graph.nodes.len())
        else {
            return false;
        };
        self.open_exhibit(index)
    }

    fn open_exhibit(&mut self, index: usize) -> bool {
        if index >= self.graph.nodes.len() {
            return false;
        }
        self.selected_progress = index;
        self.exhibit_grid = ExhibitGridNavigator::new(self.graph.nodes.len(), index);
        self.selected_play = 0;
        self.scroll_views[HISTORY_VIEW].reset();
        self.scroll_views[TEXT_VIEW].reset();
        self.replay_status.clear();
        self.leave_hall();
        self.details_open = true;
        self.sync_scroll_views(true);
        true
    }

    /// Hall input runs before every other campaign-manager routing so WASD
    /// never leaks into the modal grid while the visitor is walking.
    fn handle_hall_event(
        &mut self,
        event: &GameEvent,
        transform: MenuTransform,
    ) -> Option<EventFlow> {
        if !self.walkable_hall {
            return None;
        }
        let direction = |keycode| match keycode {
            Keycode::Up | Keycode::Char(b'w') => Some(HALL_UP),
            Keycode::Down | Keycode::Char(b's') => Some(HALL_DOWN),
            Keycode::Left | Keycode::Char(b'a') => Some(HALL_LEFT),
            Keycode::Right | Keycode::Char(b'd') => Some(HALL_RIGHT),
            _ => None,
        };
        match event {
            GameEvent::KeyDown { keycode, .. } => match keycode {
                Keycode::Char(b'h') => {
                    self.leave_hall();
                    Some(EventFlow::Skip)
                }
                Keycode::Escape => {
                    self.leave_hall();
                    Some(EventFlow::Skip)
                }
                Keycode::Return | Keycode::KpEnter | Keycode::Space => {
                    self.open_nearby_exhibit();
                    Some(EventFlow::Skip)
                }
                _ => match direction(*keycode) {
                    Some(bit) => {
                        self.hall_held |= bit;
                        Some(EventFlow::Skip)
                    }
                    None => None,
                },
            },
            GameEvent::KeyUp { keycode, .. } => direction(*keycode).map(|bit| {
                self.hall_held &= !bit;
                EventFlow::Skip
            }),
            GameEvent::MouseDown(x, y, 1, clicks) => {
                let (vx, vy) = transform.from_screen(*x, *y);
                self.input.virt_x = vx as f32;
                self.input.virt_y = vy as f32;
                // Header chrome stays reachable from the hall, including the
                // tab that returns to the modal grid and the Back button.
                if (76..116).contains(&vy) || (128..160).contains(&vy) {
                    return None;
                }
                let (px, py) = (vx - HALL_ORIGIN_X, vy - HALL_ORIGIN_Y);
                let inside = (0..HALL_VIEW_W).contains(&px) && (0..HALL_VIEW_H).contains(&py);
                if !inside {
                    return Some(EventFlow::Skip);
                }
                let camera = self.hall_camera();
                let world = camera
                    .screen_to_map(engine_coordinates::ScreenPoint::new(px as f32, py as f32));
                if let Some(index) = world
                    .and_then(|point| self.hall_layout.exhibit_at(point))
                    .filter(|index| *index < self.graph.nodes.len())
                {
                    self.selected_progress = index;
                    self.exhibit_grid = ExhibitGridNavigator::new(self.graph.nodes.len(), index);
                    if *clicks >= 2 {
                        self.open_exhibit(index);
                    }
                }
                Some(EventFlow::Skip)
            }
            GameEvent::Quit => None,
            _ => Some(EventFlow::Skip),
        }
    }

    fn details_offset(&self) -> Option<usize> {
        self.details_open
            .then(|| self.scroll_views[TEXT_VIEW].offset())
    }

    fn progress_view(&self, browsing: bool) -> ProgressViewState {
        ProgressViewState {
            selected: self.selected_progress,
            presentation: self.presentation,
            show_achievement_badges: self.show_achievement_badges,
            lifetime_totals: self.lifetime_totals,
            browsing,
            achievement_overview: self.achievement_overview,
            details_scroll: self.details_offset(),
            history_scroll: self.scroll_views[HISTORY_VIEW].offset(),
            selected_play: self.selected_play,
        }
    }

    fn sync_scroll_views(&mut self, reveal: bool) {
        let initialize = self.scroll_views[TREE_VIEW].visible_range().is_empty();
        let total_depths = self
            .graph
            .nodes
            .iter()
            .map(|n| n.depth + 1)
            .max()
            .unwrap_or(0);
        self.scroll_views[TREE_VIEW].set_total(total_depths);
        self.scroll_views[GALLERY_VIEW].set_total(self.graph.nodes.len().div_ceil(4));
        self.scroll_views[AWARDS_VIEW].set_total(
            crate::achievement_hud::permanent_badge_ids()
                .count()
                .div_ceil(2),
        );
        if let Some(node) = self.graph.nodes.get(self.selected_progress) {
            self.scroll_views[HISTORY_VIEW].set_total(node.plays.len());
            if self.details_open {
                let text_view = &mut self.scroll_views[TEXT_VIEW];
                let font = self
                    .assets
                    .progress_font
                    .as_ref()
                    .expect("mission details font");
                text_view.set_total(
                    detail_lines(node, font, text_view.content_width() - 32, &self.labels).count(),
                );
            }
            if reveal || initialize {
                self.scroll_views[TREE_VIEW].reveal(node.depth);
                self.scroll_views[GALLERY_VIEW].reveal(self.selected_progress / 4);
            }
        }
    }

    fn move_progress_page(&mut self, direction: i32) {
        let id = if self.achievement_overview {
            AWARDS_VIEW
        } else if self.presentation == CampaignPresentationMode::SherwoodMuseum {
            GALLERY_VIEW
        } else {
            TREE_VIEW
        };
        let page = self.scroll_views[id].visible_count();
        self.scroll_views[id].scroll_by(direction as isize * page as isize);
    }

    fn scroll_details(&mut self, direction: i32, history: bool) {
        if !self.details_open {
            return;
        }
        self.sync_scroll_views(false);
        let id = if history { HISTORY_VIEW } else { TEXT_VIEW };
        self.scroll_views[id].scroll_by(direction as isize);
    }

    fn open_leaderboard(&mut self, full_campaign: bool) {
        let result = if full_campaign {
            crate::leaderboard::history::open_page(&[
                ("subject", "full_campaign"),
                ("metric", "original_score"),
            ])
        } else {
            self.graph
                .nodes
                .get(self.selected_progress)
                .filter(|node| node.kind.is_field_mission())
                .and_then(|node| self.mission_basenames.get(&node.mission_id))
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    "No leaderboard mission identity is available for this entry.".to_owned()
                })
                .and_then(|mission| {
                    crate::leaderboard::history::open_page(&[
                        ("subject", "campaign"),
                        ("metric", "original_score"),
                        ("mission", mission),
                    ])
                })
        };
        self.replay_status = match result {
            Ok(()) => "Leaderboard opened in your browser.".into(),
            Err(error) => {
                tracing::error!("{error}");
                error
            }
        };
    }

    fn submit_or_open_selected_play(&mut self) {
        let result = (|| -> Result<String, String> {
            let play = self
                .graph
                .nodes
                .get(self.selected_progress)
                .and_then(|node| node.plays.get(self.selected_play))
                .ok_or("No play is selected")?;
            let path = play
                .recording
                .as_deref()
                .ok_or("No recording is available for this play")?;
            let info = self.recording_index.submission_info(path);
            if let Some(url) = info.url {
                crate::leaderboard::history::open_url(&url)?;
                return Ok("Submission opened in your browser.".into());
            }
            if !info.can_submit {
                return Err(info.message);
            }
            if play.attempt.outcome() != robin_engine::campaign_history::MissionAttemptOutcome::Won
            {
                return Err("Only successful mission recordings can be submitted.".into());
            }
            let campaign_run_id = play
                .campaign_run_id
                .ok_or("Recording has no campaign identity")?;
            #[cfg(target_arch = "wasm32")]
            {
                let _ = campaign_run_id;
                Err("Local replay submission is unavailable in this browser.".into())
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let edition = crate::game_session::leaderboard_runtime::installed_content_edition(
                    &self.application,
                );
                self.recording_index.submit_recording(
                    path,
                    (
                        play.attempt.key(campaign_run_id),
                        play.attempt.completed_at_unix_seconds(),
                    ),
                    edition,
                )?;
                self.registration =
                    robin_util::sync::lock(&self.recording_index.submissions).registration(path);
                Ok("Checking leaderboard registration...".into())
            }
        })();
        self.replay_status = match result {
            Ok(message) => message,
            Err(error) => {
                tracing::error!("Replay submission: {error}");
                error
            }
        };
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn registration_open(&self) -> bool {
        self.registration
            .as_ref()
            .is_some_and(|handle| robin_util::sync::lock(handle).is_some())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn registration_event(&mut self, event: &GameEvent, transform: MenuTransform) {
        let handle = self
            .registration
            .as_ref()
            .expect("registration handle")
            .clone();
        let mut slot = robin_util::sync::lock(&handle);
        if let Some(registration) = slot.as_mut() {
            registration.event(event, transform, (240, 220));
            if registration.cancelled {
                self.registration = None;
                self.replay_status = "Replay submission cancelled.".into();
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn draw_registration(&self, renderer: &mut Renderer, transform: MenuTransform) {
        if let Some(handle) = &self.registration
            && let Some(registration) = robin_util::sync::lock(handle).as_mut()
        {
            let font = self.assets.progress_font.as_ref().expect("campaign font");
            registration.draw(renderer, font, transform, (240, 220));
        }
    }

    fn watch_selected_play(&mut self) {
        let Some(play) = self
            .graph
            .nodes
            .get(self.selected_progress)
            .and_then(|node| node.plays.get(self.selected_play))
        else {
            return;
        };
        self.replay_status = match play.recording.as_deref() {
            Some(path) => match crate::mission_replays::watch(
                path,
                (
                    play.attempt.key(
                        play.campaign_run_id
                            .expect("linked recording requires a campaign identity"),
                    ),
                    play.attempt.completed_at_unix_seconds(),
                ),
            ) {
                Ok(()) => "Replay opened in a separate window.".into(),
                Err(error) => {
                    tracing::error!(recording = %path.display(), "{error}");
                    error
                }
            },
            None => "No recording is available for this play.".into(),
        };
    }

    fn handle_scroll_event(&mut self, event: &GameEvent, transform: MenuTransform) -> bool {
        let pointer = (self.input.virt_x as i32, self.input.virt_y as i32);
        let ids: &[usize] = if self.details_open {
            &[TEXT_VIEW, HISTORY_VIEW]
        } else if self.achievement_overview {
            &[AWARDS_VIEW]
        } else if self.presentation == CampaignPresentationMode::SherwoodMuseum {
            &[GALLERY_VIEW]
        } else if self.presentation == CampaignPresentationMode::ProgressTree {
            &[TREE_VIEW]
        } else {
            &[]
        };
        let mut consumed = false;
        for &id in ids {
            if self.scroll_views[id].handle_event(event, transform, pointer) {
                consumed = true;
                break;
            }
        }

        consumed
    }

    fn handle_detail_event(
        &mut self,
        event: GameEvent,
        transform: MenuTransform,
    ) -> Option<GameEvent> {
        if self.presentation != CampaignPresentationMode::ClassicMap {
            let action = match &event {
                GameEvent::KeyDown {
                    keycode: Keycode::Char(b'l'),
                    ..
                } => Some(false),
                GameEvent::KeyDown {
                    keycode: Keycode::Char(b'f'),
                    ..
                } => Some(true),
                GameEvent::MouseDown(x, y, 1, _) => {
                    let (x, y) = transform.from_screen(*x, *y);
                    if (32..340).contains(&x) && (712..752).contains(&y) {
                        Some(true)
                    } else if !self.achievement_overview
                        && ((self.details_open
                            && (738..992).contains(&x)
                            && (176..212).contains(&y))
                            || (!self.details_open
                                && (222..574).contains(&x)
                                && (490..526).contains(&y)))
                    {
                        Some(false)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(full) = action {
                self.open_leaderboard(full);
                return None;
            }
        }
        if self.details_open {
            let history = (560.0..992.0).contains(&self.input.virt_x);
            let step = match event {
                GameEvent::KeyDown {
                    keycode: Keycode::PageDown,
                    ..
                } => Some(if history {
                    5
                } else {
                    DETAIL_VISIBLE_LINES as i32
                }),
                GameEvent::KeyDown {
                    keycode: Keycode::PageUp,
                    ..
                } => Some(if history {
                    -5
                } else {
                    -(DETAIL_VISIBLE_LINES as i32)
                }),
                GameEvent::MouseWheel(_) => return None,
                _ => None,
            };
            if let Some(step) = step {
                self.scroll_details(step, history);
                return None;
            }
        }
        if self.details_open && !self.graph.nodes.is_empty() {
            match event {
                GameEvent::KeyDown {
                    keycode: Keycode::Left | Keycode::Right,
                    ..
                } => {
                    let step = if matches!(
                        event,
                        GameEvent::KeyDown {
                            keycode: Keycode::Left,
                            ..
                        }
                    ) {
                        -1
                    } else {
                        1
                    };
                    self.selected_progress = self
                        .selected_progress
                        .saturating_add_signed(step)
                        .min(self.graph.nodes.len() - 1);
                    self.exhibit_grid =
                        ExhibitGridNavigator::new(self.graph.nodes.len(), self.selected_progress);
                    self.selected_play = 0;
                    self.scroll_views[HISTORY_VIEW].reset();
                    self.details_open = true;
                    self.scroll_views[TEXT_VIEW].reset();
                    self.replay_status.clear();
                    self.sync_scroll_views(true);
                    return None;
                }
                GameEvent::KeyDown {
                    keycode: Keycode::Escape,
                    ..
                } => {
                    self.details_open = false;
                    return None;
                }
                GameEvent::KeyDown {
                    keycode: Keycode::Up | Keycode::Down,
                    ..
                } => {
                    let count = self
                        .graph
                        .nodes
                        .get(self.selected_progress)
                        .map_or(0, |node| node.plays.len());
                    let step = if matches!(
                        event,
                        GameEvent::KeyDown {
                            keycode: Keycode::Up,
                            ..
                        }
                    ) {
                        -1
                    } else {
                        1
                    };
                    self.selected_play = self
                        .selected_play
                        .saturating_add_signed(step)
                        .min(count.saturating_sub(1));
                    if count > 0 {
                        self.scroll_views[HISTORY_VIEW].reveal(self.selected_play);
                    }
                    self.replay_status.clear();
                    return None;
                }
                GameEvent::KeyDown {
                    keycode: Keycode::Char(b's'),
                    ..
                } => {
                    self.submit_or_open_selected_play();
                    return None;
                }
                GameEvent::KeyDown {
                    keycode: Keycode::Return | Keycode::KpEnter | Keycode::Space,
                    ..
                } => {
                    self.watch_selected_play();
                    return None;
                }
                GameEvent::MouseDown(x, y, 1, clicks) => {
                    let (x, y) = transform.from_screen(x, y);
                    self.input.virt_x = x as f32;
                    self.input.virt_y = y as f32;
                    if let Some(index) = self.scroll_views[HISTORY_VIEW].row_at(x, y) {
                        if index < self.graph.nodes[self.selected_progress].plays.len() {
                            self.selected_play = index;
                            self.replay_status.clear();
                            if clicks >= 2 {
                                self.watch_selected_play();
                            }
                        }
                        return None;
                    }
                    if (560..768).contains(&x) && (630..666).contains(&y) {
                        self.watch_selected_play();
                        return None;
                    }
                    if (780..992).contains(&x) && (630..666).contains(&y) {
                        self.submit_or_open_selected_play();
                        return None;
                    }
                }
                _ => {}
            }
        }

        Some(event)
    }

    fn poll_recording_index(&mut self) {
        if let Some(completion) = self.recording_index.take_completion() {
            load_recording_links(&self.recording_index, &mut self.graph);
            if let Err(error) = completion {
                tracing::warn!("Cannot index previous recordings: {error}");
                self.replay_status = format!("Recording index unavailable: {error}");
            }
        }
    }

    fn handle_events(
        &mut self,
        events: Vec<GameEvent>,
        transform: MenuTransform,
        browsing: bool,
    ) -> Option<CampaignMapChoice> {
        self.poll_recording_index();
        #[cfg(not(target_arch = "wasm32"))]
        robin_util::sync::lock(&self.recording_index.submissions).poll(&self.application);
        #[cfg(not(target_arch = "wasm32"))]
        if !self.registration_open()
            && let Some(handle) =
                robin_util::sync::lock(&self.recording_index.submissions).active_registration()
        {
            self.registration = Some(handle);
        }
        let mut final_choice = None;
        let input_enabled = self.pseudo_debrief_started_at_ms.is_none()
            || self.pseudo_debrief_due(crate::window::process_uptime_ms());

        self.sync_scroll_views(false);
        for event in events {
            // Walking owns every key until the visitor leaves the hall; only
            // header chrome stays reachable so the tabs and Back keep working.
            if let Some(flow) = self.handle_hall_event(&event, transform) {
                if matches!(flow, EventFlow::Finish(_)) {
                    final_choice = match flow {
                        EventFlow::Finish(choice) => Some(choice),
                        _ => unreachable!(),
                    };
                    break;
                }
                continue;
            }
            // Campaign manager predates the shared modal widget bridge, so
            // normalize controller navigation here before its keyboard-only
            // event routing. This also makes B consistently close details or
            // leave the manager.
            let event = match self.input.gamepad_direction(&event) {
                Some(keycode) => GameEvent::KeyDown {
                    keycode,
                    physical_key: None,
                },
                None => match event {
                    GameEvent::GamepadButton {
                        button: crate::gfx_types::GamepadButton::East,
                        pressed: true,
                        ..
                    } => GameEvent::KeyDown {
                        keycode: Keycode::Escape,
                        physical_key: None,
                    },
                    event => event,
                },
            };
            #[cfg(not(target_arch = "wasm32"))]
            if self.registration_open() && !matches!(event, GameEvent::Quit) {
                self.input.update_from_event(&event, transform);
                self.registration_event(&event, transform);
                continue;
            }
            let previous_selection = self.selected_progress;
            if !input_enabled {
                self.input.update_from_event(&event, transform);
                continue;
            }
            self.sync_scroll_views(false);
            self.input.update_from_event(&event, transform);
            if self.handle_scroll_event(&event, transform) {
                continue;
            }
            let Some(event) = self.handle_detail_event(event, transform) else {
                continue;
            };
            let flow = match event {
                GameEvent::Quit => EventFlow::Finish(CampaignMapChoice::Quit),
                GameEvent::KeyDown { keycode, .. } => self.handle_key_down(keycode, browsing),
                GameEvent::MouseWheel(_) => EventFlow::Continue,
                GameEvent::MouseMove { x, y, .. } => {
                    let (vx, vy) = transform.from_screen(x, y);
                    self.input.virt_x = vx as f32;
                    self.input.virt_y = vy as f32;
                    EventFlow::Continue
                }
                GameEvent::MouseDown(x, y, 1, clicks) => {
                    self.handle_mouse_click(x, y, clicks, transform, browsing)
                }
                _ => EventFlow::Continue,
            };
            match flow {
                EventFlow::Continue => {}
                EventFlow::Skip => continue,
                EventFlow::Finish(choice) => {
                    final_choice = Some(choice);
                    break;
                }
            }
            if let Some(choice) = self.finish_event(&event, previous_selection) {
                final_choice = Some(choice);
                break;
            }
        }

        self.sync_scroll_views(false);
        final_choice
    }

    /// Key arms keep the original guard order; only `KeyDown` reaches here.
    fn handle_key_down(&mut self, keycode: Keycode, browsing: bool) -> EventFlow {
        if keycode == Keycode::Char(b'h')
            && self.presentation != CampaignPresentationMode::ClassicMap
        {
            if self.walkable_hall {
                self.leave_hall();
            } else {
                self.enter_hall();
            }
            return EventFlow::Skip;
        }
        match keycode {
            Keycode::Char(b'r' | b'd' | b'b')
                if self.presentation != CampaignPresentationMode::ClassicMap =>
            {
                self.details_open = !self.details_open;
                self.scroll_views[TEXT_VIEW].reset();
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
                self.achievement_overview = false;
            }
            Keycode::Escape => return EventFlow::Finish(CampaignMapChoice::Quit),
            Keycode::Tab => {
                self.leave_hall();
                self.achievement_overview = false;
                self.details_open = false;
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
                self.presentation = match self.presentation {
                    CampaignPresentationMode::ClassicMap => CampaignPresentationMode::ProgressTree,
                    CampaignPresentationMode::ProgressTree => {
                        self.exhibit_grid = ExhibitGridNavigator::new(
                            self.graph.nodes.len(),
                            self.selected_progress,
                        );
                        CampaignPresentationMode::SherwoodMuseum
                    }
                    CampaignPresentationMode::SherwoodMuseum => {
                        CampaignPresentationMode::ProgressTree
                    }
                };
            }
            Keycode::Char(b'a')
                if self.presentation != CampaignPresentationMode::ClassicMap
                    && self.show_achievement_badges =>
            {
                self.achievement_overview = !self.achievement_overview;
                self.details_open = false;
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
            }
            Keycode::PageDown if self.presentation != CampaignPresentationMode::ClassicMap => {
                self.move_progress_page(1)
            }
            Keycode::PageUp if self.presentation != CampaignPresentationMode::ClassicMap => {
                self.move_progress_page(-1)
            }
            Keycode::Left | Keycode::Right
                if self.presentation == CampaignPresentationMode::ProgressTree =>
            {
                let dx = if keycode == Keycode::Left { -1 } else { 1 };
                self.selected_progress = tree_neighbor(&self.graph, self.selected_progress, dx, 0);
            }
            Keycode::Up
                if self.presentation == CampaignPresentationMode::ClassicMap
                    && !self.items.is_empty() =>
            {
                self.selected_classic = self.selected_classic.saturating_sub(1)
            }
            Keycode::Down
                if self.presentation == CampaignPresentationMode::ClassicMap
                    && self.selected_classic + 1 < self.items.len() =>
            {
                self.selected_classic += 1
            }
            Keycode::Up if self.presentation != CampaignPresentationMode::ClassicMap => {
                match self.presentation {
                    CampaignPresentationMode::ProgressTree => {
                        self.selected_progress =
                            tree_neighbor(&self.graph, self.selected_progress, 0, -1)
                    }
                    CampaignPresentationMode::SherwoodMuseum => {
                        self.exhibit_grid.navigate(0, -1);
                        self.selected_progress = self.exhibit_grid.selected;
                    }
                    CampaignPresentationMode::ClassicMap => unreachable!(),
                }
            }
            Keycode::Down if self.presentation != CampaignPresentationMode::ClassicMap => {
                match self.presentation {
                    CampaignPresentationMode::ProgressTree => {
                        self.selected_progress =
                            tree_neighbor(&self.graph, self.selected_progress, 0, 1)
                    }
                    CampaignPresentationMode::SherwoodMuseum => {
                        self.exhibit_grid.navigate(0, 1);
                        self.selected_progress = self.exhibit_grid.selected;
                    }
                    CampaignPresentationMode::ClassicMap => unreachable!(),
                }
            }
            Keycode::Left if self.presentation == CampaignPresentationMode::SherwoodMuseum => {
                self.exhibit_grid.navigate(-1, 0);
                self.selected_progress = self.exhibit_grid.selected;
            }
            Keycode::Right if self.presentation == CampaignPresentationMode::SherwoodMuseum => {
                self.exhibit_grid.navigate(1, 0);
                self.selected_progress = self.exhibit_grid.selected;
            }
            Keycode::Return | Keycode::KpEnter | Keycode::Space
                if self.presentation == CampaignPresentationMode::ClassicMap
                    && !self.items.is_empty() =>
            {
                let item = &self.items[self.selected_classic];
                if item.availability.starts_mission() {
                    return EventFlow::Finish(CampaignMapChoice::SelectMission(item.mission_idx));
                }
                tracing::info!(
                    "campaign map: mission {} is {}; start refused",
                    item.mission_idx,
                    item.availability.label()
                );
            }
            Keycode::Return | Keycode::KpEnter | Keycode::Space
                if self.presentation == CampaignPresentationMode::ClassicMap
                    && self.items.is_empty() =>
            {
                return EventFlow::Finish(CampaignMapChoice::Quit);
            }
            Keycode::Return | Keycode::KpEnter | Keycode::Space
                if self.presentation != CampaignPresentationMode::ClassicMap
                    && !browsing
                    && !self.achievement_overview
                    && !self.details_open
                    && !self.graph.nodes.is_empty()
                    && self.graph.nodes[self.selected_progress].selectable =>
            {
                return EventFlow::Finish(CampaignMapChoice::SelectMission(
                    self.graph.nodes[self.selected_progress].mission_idx,
                ));
            }
            _ => {}
        }
        EventFlow::Continue
    }

    /// The classic map's pointer mapping: the virtual cursor while it is over
    /// the map surface, and `None` while it is anywhere else in the window.
    ///
    /// Positions outside the panel are ignored for hit-testing. They are not
    /// clamped onto an edge pin, and they are not dropped before the map sees
    /// them: the cursor keeps following the OS pointer across the whole window
    /// while the map is open.
    fn classic_pointer(&self) -> Option<(i32, i32)> {
        let x = self.input.virt_x as i32;
        let y = self.input.virt_y as i32;
        ((0..MAP_W).contains(&x) && (0..MAP_H).contains(&y)).then_some((x, y))
    }

    fn handle_mouse_click(
        &mut self,
        x: i32,
        y: i32,
        clicks: u8,
        transform: MenuTransform,
        browsing: bool,
    ) -> EventFlow {
        let (vx, vy) = transform.from_screen(x, y);
        self.input.virt_x = vx as f32;
        self.input.virt_y = vy as f32;
        if self.presentation != CampaignPresentationMode::ClassicMap
            && let Some(flow) = self.handle_progress_chrome_click(vx, vy, browsing)
        {
            return flow;
        }
        if self.presentation != CampaignPresentationMode::ClassicMap
            && !self.achievement_overview
            && !self.details_open
            && let Some(index) = progress_hit_test_scrolled(
                &self.graph,
                self.presentation,
                self.selected_progress,
                vx,
                vy,
                self.scroll_views[if self.presentation == CampaignPresentationMode::ProgressTree {
                    TREE_VIEW
                } else {
                    GALLERY_VIEW
                }]
                .offset(),
            )
        {
            self.selected_progress = index;
            self.exhibit_grid = ExhibitGridNavigator::new(self.graph.nodes.len(), index);
            if clicks >= 2 {
                self.details_open = true;
                self.scroll_views[TEXT_VIEW].reset();
                self.scroll_views[HISTORY_VIEW].reset();
                self.selected_play = 0;
                self.replay_status.clear();
            }
        }
        EventFlow::Continue
    }

    /// Tabs, pager and launch button of the progress screens. `None` means
    /// the click missed every chrome region and falls through to node hits.
    fn handle_progress_chrome_click(
        &mut self,
        vx: i32,
        vy: i32,
        browsing: bool,
    ) -> Option<EventFlow> {
        if (76..116).contains(&vy) {
            return Some(self.handle_progress_tab_click(vx));
        }
        if (128..160).contains(&vy) && (700..992).contains(&vx) {
            if self.walkable_hall {
                self.leave_hall();
            } else {
                self.enter_hall();
            }
            return Some(EventFlow::Skip);
        }
        if (490..526).contains(&vy) && !self.achievement_overview && !self.details_open {
            if (588..804).contains(&vx) {
                self.details_open = true;
                self.scroll_views[TEXT_VIEW].reset();
                self.scroll_views[HISTORY_VIEW].reset();
                self.selected_play = 0;
                self.replay_status.clear();
            }
            if (32..208).contains(&vx) {
                self.move_progress_page(-1);
            }
            if (816..992).contains(&vx) {
                self.move_progress_page(1);
            }
            return Some(EventFlow::Skip);
        }
        if (712..752).contains(&vy)
            && (840..992).contains(&vx)
            && !browsing
            && !self.achievement_overview
            && !self.details_open
            && self
                .graph
                .nodes
                .get(self.selected_progress)
                .is_some_and(|n| n.selectable)
        {
            return Some(EventFlow::Finish(CampaignMapChoice::SelectMission(
                self.graph.nodes[self.selected_progress].mission_idx,
            )));
        }
        None
    }

    fn handle_progress_tab_click(&mut self, vx: i32) -> EventFlow {
        match vx {
            32..=207 => {
                self.presentation = CampaignPresentationMode::ProgressTree;
                self.achievement_overview = false;
                self.details_open = false;
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
            }
            220..=427 => {
                self.presentation = CampaignPresentationMode::SherwoodMuseum;
                self.achievement_overview = false;
                self.details_open = false;
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
            }
            440..=647 if self.show_achievement_badges => {
                self.achievement_overview = !self.achievement_overview;
                self.details_open = false;
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
            }
            884..=991 => {
                if std::mem::take(&mut self.details_open) {
                    return EventFlow::Skip;
                }
                return EventFlow::Finish(CampaignMapChoice::Quit);
            }
            660..=867 => {
                self.details_open = !self.details_open;
                self.scroll_views[TEXT_VIEW].reset();
                self.selected_play = 0;
                self.scroll_views[HISTORY_VIEW].reset();
                self.replay_status.clear();
                self.achievement_overview = false;
            }
            _ => {}
        }
        self.exhibit_grid =
            ExhibitGridNavigator::new(self.graph.nodes.len(), self.selected_progress);
        EventFlow::Skip
    }

    /// Per-event tail: selection-change resets, scroll sync and the classic
    /// widget frame. Returns a choice when a classic widget was activated.
    fn finish_event(
        &mut self,
        event: &GameEvent,
        previous_selection: usize,
    ) -> Option<CampaignMapChoice> {
        if previous_selection != self.selected_progress && self.details_open {
            self.details_open = true;
            self.scroll_views[TEXT_VIEW].reset();
            self.selected_play = 0;
            self.scroll_views[HISTORY_VIEW].reset();
            self.replay_status.clear();
        }

        if matches!(
            event,
            GameEvent::KeyDown {
                keycode: Keycode::Left | Keycode::Right | Keycode::Up | Keycode::Down,
                ..
            }
        ) {
            self.sync_scroll_views(true);
        }
        if self.presentation == CampaignPresentationMode::ClassicMap {
            // The classic map paints a 640x480 panel inside the window. Feed
            // the widget frame through the panel's own pointer mapping so a
            // pointer outside it hits nothing, while the event itself still
            // reached the map and moved the cursor.
            let position = self.classic_pointer().map_or_else(
                || engine_coordinates::ScreenPoint::new(-1.0, -1.0),
                |(x, y)| engine_coordinates::ScreenPoint::new(x as f32, y as f32),
            );
            let widget_input = self.input.as_widget_input_at(position);
            let events = self.frame.process_input(&widget_input);
            self.input.end_frame();

            for (idx, item) in self.items.iter().enumerate() {
                if pin_is_interactive(item)
                    && self
                        .frame
                        .widget(item.loc_idx as u32)
                        .is_some_and(|w| w.base().state != UiState::Default)
                {
                    self.selected_classic = idx;
                }
            }

            // The decorative pictures on the panel report an activation for a
            // click anywhere on it, and they are added before the pins. Resolve
            // the action by widget id so a pin click is not lost behind the
            // artwork that carries it.
            let activated = events
                .iter()
                .filter(|event| event.msg_type == UiMsg::WidgetActivated)
                .map(|event| event.origin_widget_id)
                .find(|id| {
                    *id == CLOSE_WIDGET_ID
                        || self.items.iter().any(|item| item.loc_idx as u32 == *id)
                });
            if let Some(id) = activated {
                if id == CLOSE_WIDGET_ID {
                    return Some(CampaignMapChoice::Quit);
                }
                if let Some(item) = self.items.iter().find(|item| item.loc_idx as u32 == id) {
                    if item.availability.starts_mission() {
                        return Some(CampaignMapChoice::SelectMission(item.mission_idx));
                    }
                    tracing::info!(
                        "campaign map: pin for mission {} is {}; start refused",
                        item.mission_idx,
                        item.availability.label()
                    );
                }
            }
        }
        None
    }
}

/// Outcome of routing one campaign-screen event through a per-event handler.
enum EventFlow {
    /// Run the per-event tail (`finish_event`).
    Continue,
    /// Skip the per-event tail, like `continue` in the event loop.
    Skip,
    /// Close the screen with this choice.
    Finish(CampaignMapChoice),
}

// TODO: Move campaign-manager labels and status text into the localization catalog.
const TREE_VIEW: usize = 0;
const GALLERY_VIEW: usize = 1;
const AWARDS_VIEW: usize = 2;
const HISTORY_VIEW: usize = 3;
const TEXT_VIEW: usize = 4;

fn campaign_scroll_views(assets: &CampaignMapAssets) -> [ScrollView; 5] {
    // Geometry remains available to headless input tests without GPU assets.
    let width = assets.scrollbar[0].map_or(16, |s| s.width);
    let min_thumb = assets.scrollbar[3]
        .zip(assets.scrollbar[5])
        .map_or(16, |(a, b)| a.height + b.height);
    let make = |bounds, row, horizontal| {
        ScrollView::with_geometry(bounds, row, width, min_thumb, horizontal)
    };
    let mut views = [
        make([32, 176, 960, 310], 240, true),
        make([32, 176, 960, 300], 100, false),
        make([32, 176, 960, 472], 236, false),
        make([560, 260, 432, 360], 72, false),
        make([32, 254, 512, 408], 25, false),
    ];
    views[TEXT_VIEW].set_wheel_step(3);
    views
}

#[cfg(test)]
fn progress_node_rect(
    graph: &CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    selected: usize,
    index: usize,
) -> (i32, i32, i32, i32) {
    let offset = if presentation == CampaignPresentationMode::ProgressTree {
        graph.nodes[selected].depth.saturating_sub(1).min(
            graph
                .nodes
                .iter()
                .map(|n| n.depth)
                .max()
                .unwrap_or(0)
                .saturating_sub(3),
        )
    } else {
        selected / PROGRESS_PAGE_SIZE * 3
    };
    progress_node_rect_scrolled(graph, presentation, selected, index, offset)
}
#[cfg(test)]
fn progress_hit_test(
    graph: &CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    selected: usize,
    x: i32,
    y: i32,
) -> Option<usize> {
    graph.nodes.iter().enumerate().find_map(|(i, _)| {
        let rect = progress_node_rect(graph, presentation, selected, i);
        let (rx, ry, w, h) = rect;
        (card_visible(rect) && (rx..rx + w).contains(&x) && (ry..ry + h).contains(&y)).then_some(i)
    })
}

const PROGRESS_W: i32 = 1024;
const PROGRESS_H: i32 = 768;
#[cfg(test)]
const PROGRESS_PAGE_SIZE: usize = 12;
const CARD_W: i32 = 216;
const CARD_H: i32 = 84;

fn progress_transform(width: i32, height: i32) -> MenuTransform {
    MenuTransform {
        origin_x: (width - PROGRESS_W) / 2,
        origin_y: (height - PROGRESS_H) / 2,
    }
}

fn tree_neighbor(graph: &CampaignProgressGraph, selected: usize, dx: i32, dy: i32) -> usize {
    if graph.nodes.is_empty() {
        return 0;
    }
    let current = &graph.nodes[selected];
    graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            if dx != 0 {
                if dx < 0 {
                    node.depth < current.depth
                } else {
                    node.depth > current.depth
                }
            } else {
                node.depth == current.depth
                    && if dy < 0 {
                        node.lane < current.lane
                    } else {
                        node.lane > current.lane
                    }
            }
        })
        .min_by_key(|(_, node)| {
            (
                node.depth.abs_diff(current.depth),
                node.lane.abs_diff(current.lane),
            )
        })
        .map_or(selected, |(index, _)| index)
}

fn progress_node_rect_scrolled(
    graph: &CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    selected: usize,
    index: usize,
    offset: usize,
) -> (i32, i32, i32, i32) {
    let (column, row) = match presentation {
        CampaignPresentationMode::ProgressTree => {
            let focus = &graph.nodes[selected];
            let first_depth = offset;
            // Keep the story route visible while paging its side branches.
            let first_branch = focus.lane.saturating_sub(1) / 2 * 2 + 1;
            let lane = graph.nodes[index].lane;
            (
                graph.nodes[index].depth as i32 - first_depth as i32,
                if lane == 0 {
                    0
                } else if (first_branch..first_branch + 2).contains(&lane) {
                    (lane - first_branch + 1) as i32
                } else {
                    -1
                },
            )
        }
        CampaignPresentationMode::SherwoodMuseum => {
            let page_index = index as i32 - (offset * 4) as i32;
            (page_index.rem_euclid(4), page_index.div_euclid(4))
        }
        CampaignPresentationMode::ClassicMap => unreachable!(),
    };
    (
        32 + column
            * if presentation == CampaignPresentationMode::SherwoodMuseum {
                234
            } else {
                240
            },
        176 + row * 100,
        CARD_W,
        CARD_H,
    )
}

fn card_visible(rect: (i32, i32, i32, i32)) -> bool {
    let (x, y, w, h) = rect;
    x >= 32 && x + w <= 992 && y >= 176 && y + h <= 464
}

fn visible_progress_cards(
    graph: &CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    selected: usize,
    offset: usize,
) -> impl Iterator<
    Item = (
        usize,
        &crate::campaign_progress::CampaignProgressNode,
        (i32, i32, i32, i32),
    ),
> {
    graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(move |(index, node)| {
            let rect = progress_node_rect_scrolled(graph, presentation, selected, index, offset);
            card_visible(rect).then_some((index, node, rect))
        })
}

fn progress_hit_test_scrolled(
    graph: &CampaignProgressGraph,
    presentation: CampaignPresentationMode,
    selected: usize,
    x: i32,
    y: i32,
    offset: usize,
) -> Option<usize> {
    visible_progress_cards(graph, presentation, selected, offset).find_map(
        |(index, _, (rx, ry, w, h))| {
            ((rx..rx + w).contains(&x) && (ry..ry + h).contains(&y)).then_some(index)
        },
    )
}

fn progress_rect(
    renderer: &mut Renderer,
    transform: MenuTransform,
    rect: (i32, i32, i32, i32),
    color: (u8, u8, u8),
) {
    let (x, y, w, h) = rect;
    renderer.render_gpu_rect(
        transform.origin_x + x,
        transform.origin_y + y,
        w,
        h,
        [color.0, color.1, color.2, 255],
    );
}

fn progress_text(
    renderer: &mut Renderer,
    font: &Font,
    transform: MenuTransform,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
) {
    let text = fit_progress_text(font, text, width);
    layout::render_text_virt_font(renderer, font, transform, &text, x, y);
}

fn fit_progress_text<'a>(font: &Font, text: &'a str, width: i32) -> std::borrow::Cow<'a, str> {
    fit_progress_text_by(text, width, |candidate| font.text_width(candidate))
}

fn fit_progress_text_by(
    text: &str,
    width: i32,
    measure: impl Fn(&str) -> i32,
) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    use unicode_segmentation::UnicodeSegmentation;

    if measure(text) <= width {
        return Cow::Borrowed(text);
    }
    let mut candidate = String::with_capacity(text.len() + 3);
    candidate.push_str(text);
    candidate.push_str("...");
    for (index, _) in text.grapheme_indices(true).rev() {
        candidate.truncate(index);
        candidate.push_str("...");
        if measure(&candidate) <= width {
            break;
        }
    }
    // Preserve the campaign view's marker even when the width cannot fit it.
    Cow::Owned(candidate)
}

#[cfg(test)]
mod text_fitting_tests {
    use super::*;
    #[test]
    fn progress_text_fitting_borrows_labels_and_preserves_grapheme_truncation() {
        use std::borrow::Cow;
        use unicode_segmentation::UnicodeSegmentation;

        let measure = |text: &str| text.chars().count() as i32;
        for text in ["", "abc", "e\u{0301}clair", "👩‍💻🏹ab", "a b c"] {
            for width in -1..=measure(text) + 4 {
                // Reference the previous reverse scan, including its too-small-width policy.
                let expected = if measure(text) <= width {
                    text.to_owned()
                } else {
                    let mut end = text.len();
                    for (index, _) in text.grapheme_indices(true).rev() {
                        end = index;
                        if measure(&format!("{}...", &text[..end])) <= width {
                            break;
                        }
                    }
                    format!("{}...", &text[..end])
                };
                let actual = fit_progress_text_by(text, width, measure);
                assert_eq!(actual, expected, "{text:?}, {width}");
                if measure(text) <= width {
                    assert!(matches!(actual, Cow::Borrowed(_)));
                    assert_eq!(actual.as_ptr(), text.as_ptr());
                }
            }
        }
    }

    #[test]
    fn progress_text_fitting_measures_complete_marked_candidates() {
        let result = fit_progress_text_by("abcd", 2, |candidate| match candidate {
            "abcd" | "abc..." => 10,
            "ab..." => 2,
            _ => panic!("the reverse scan should stop on the first fitting candidate"),
        });
        assert_eq!(result, "ab...");
    }
}

fn progress_button(
    renderer: &mut Renderer,
    font: &Font,
    transform: MenuTransform,
    label: &str,
    rect: (i32, i32, i32, i32),
    active: bool,
) {
    let (x, y, w, h) = rect;
    progress_rect(
        renderer,
        transform,
        rect,
        if active { (48, 39, 17) } else { (15, 23, 16) },
    );
    progress_rect(
        renderer,
        transform,
        (x, y + h - 2, w, 2),
        if active { (191, 164, 93) } else { (74, 82, 66) },
    );
    progress_text(
        renderer,
        font,
        transform,
        label,
        x + 12,
        y + (h - font.height() as i32) / 2,
        w - 24,
    );
}

fn permanent_achievement_status(
    current: robin_engine::achievement::AchievementAggregationProgress,
    archived: robin_engine::achievement::AchievementAggregationProgress,
) -> &'static str {
    use robin_engine::achievement::AchievementAggregationStatus;
    if current.earned() || archived.earned() {
        "Earned"
    } else if current.status == AchievementAggregationStatus::Unverifiable
        || archived.status == AchievementAggregationStatus::Unverifiable
    {
        "Unverified - incomplete records"
    } else {
        "Not earned"
    }
}

fn current_achievement_status(
    progress: robin_engine::achievement::AchievementAggregationProgress,
) -> String {
    use robin_engine::achievement::AchievementAggregationStatus;
    let status = match progress.status {
        AchievementAggregationStatus::Earned => "earned".to_owned(),
        AchievementAggregationStatus::Unverifiable => "incomplete records".to_owned(),
        AchievementAggregationStatus::MissingRequirements => "requirements not met".to_owned(),
        AchievementAggregationStatus::InProgress if progress.required_missions != 0 => format!(
            "{} / {} missions",
            progress.earned_missions, progress.required_missions
        ),
        AchievementAggregationStatus::InProgress => "in progress".to_owned(),
    };
    format!("Current campaign: {status}")
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct ProgressViewState {
    selected: usize,
    presentation: CampaignPresentationMode,
    show_achievement_badges: bool,
    lifetime_totals: robin_engine::campaign_history::CampaignHistoryTotals,
    browsing: bool,
    achievement_overview: bool,
    details_scroll: Option<usize>,
    history_scroll: usize,
    selected_play: usize,
}

fn render_campaign_progress(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    view: ProgressViewState,
    labels: &CampaignLabels,
    replay_status: &str,
    scroll_views: Option<&[ScrollView; 5]>,
    recording_index: Option<&crate::mission_replays::RecordingIndex>,
) {
    let ProgressViewState {
        selected,
        presentation,
        achievement_overview,
        details_scroll,
        history_scroll,
        selected_play,
        ..
    } = view;
    let mut capture_views;
    let views = if let Some(views) = scroll_views {
        views
    } else {
        capture_views = campaign_scroll_views(assets);
        capture_views[TREE_VIEW]
            .set_total(graph.nodes.iter().map(|n| n.depth + 1).max().unwrap_or(0));
        capture_views[GALLERY_VIEW].set_total(graph.nodes.len().div_ceil(4));
        capture_views[AWARDS_VIEW].set_total(
            crate::achievement_hud::permanent_badge_ids()
                .count()
                .div_ceil(2),
        );
        if let Some(node) = graph.nodes.get(selected) {
            capture_views[TREE_VIEW].reveal(node.depth);
            capture_views[GALLERY_VIEW].reveal(selected / 4);
            capture_views[HISTORY_VIEW].set_total(node.plays.len());
            capture_views[HISTORY_VIEW].set_offset(history_scroll);
            if let Some(offset) = details_scroll {
                let text_view = &mut capture_views[TEXT_VIEW];
                let font = assets.progress_font.as_ref().expect("mission details font");
                text_view.set_total(
                    detail_lines(node, font, text_view.content_width() - 32, labels).count(),
                );
                capture_views[TEXT_VIEW].set_offset(offset);
            }
        }
        &capture_views
    };
    let card_offset = views[if presentation == CampaignPresentationMode::ProgressTree {
        TREE_VIEW
    } else {
        GALLERY_VIEW
    }]
    .offset();
    render_progress_header(renderer, transform, graph, assets, view, labels);
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");

    progress_button(
        renderer,
        font,
        transform,
        labels.full_board,
        (32, 712, 308, 36),
        false,
    );
    if achievement_overview {
        render_progress_achievements(renderer, transform, graph, assets, views);
        return;
    }
    if graph.nodes.is_empty() {
        progress_text(renderer, font, transform, labels.no_missions, 32, 184, 960);
        return;
    }
    let node = &graph.nodes[selected];
    if details_scroll.is_some() {
        render_mission_details(
            renderer,
            transform,
            node,
            assets,
            views,
            selected_play,
            labels,
            replay_status,
            recording_index,
        );
        return;
    }
    render_progress_cards(
        renderer,
        transform,
        graph,
        assets,
        view,
        labels,
        views,
        card_offset,
    );
    render_progress_summary(renderer, transform, graph, assets, view, labels);
    if !replay_status.is_empty() {
        progress_rect(renderer, transform, (350, 712, 478, 40), (12, 20, 13));
        progress_text(renderer, font, transform, replay_status, 356, 722, 470);
    }
}

fn render_progress_header(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    view: ProgressViewState,
    labels: &CampaignLabels,
) {
    let ProgressViewState {
        presentation,
        show_achievement_badges,
        lifetime_totals,
        achievement_overview,
        details_scroll,
        ..
    } = view;
    // Opaque panels isolate the text from both the map artwork and the menu beneath it.
    progress_rect(
        renderer,
        transform,
        (0, 0, PROGRESS_W, PROGRESS_H),
        (3, 6, 4),
    );
    progress_rect(renderer, transform, (16, 16, 992, 736), (7, 12, 8));
    progress_rect(renderer, transform, (16, 16, 992, 2), (157, 137, 81));
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");
    let title_font = assets
        .progress_title_font
        .as_ref()
        .expect("campaign title font");
    let gallery = presentation == CampaignPresentationMode::SherwoodMuseum;
    progress_text(renderer, title_font, transform, labels.title, 32, 30, 560);
    progress_text(
        renderer,
        font,
        transform,
        &if achievement_overview {
            String::new()
        } else if gallery {
            format!(
                "{} wins / {}h {:02}m recorded",
                lifetime_totals.wins,
                lifetime_totals.known_duration_seconds / 3600,
                lifetime_totals.known_duration_seconds / 60 % 60
            )
        } else {
            format!(
                "{} / {} missions completed",
                graph.completed_missions, graph.known_missions
            )
        },
        640,
        38,
        352,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.campaign_tab,
        (32, 76, 176, 40),
        presentation == CampaignPresentationMode::ProgressTree
            && !achievement_overview
            && details_scroll.is_none(),
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.hall_tab,
        (220, 76, 208, 40),
        presentation == CampaignPresentationMode::SherwoodMuseum
            && !achievement_overview
            && details_scroll.is_none(),
    );
    if show_achievement_badges {
        progress_button(
            renderer,
            font,
            transform,
            labels.achievements_tab,
            (440, 76, 208, 40),
            achievement_overview,
        );
    }
    progress_button(
        renderer,
        font,
        transform,
        labels.details_tab,
        (660, 76, 208, 40),
        details_scroll.is_some(),
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.back,
        (884, 76, 108, 40),
        false,
    );
    // The hint row also owns the entry point to the freely walkable hall,
    // so the modal grid and the world-space view share one header.
    progress_text(
        renderer,
        font,
        transform,
        if details_scroll.is_some() {
            labels.hint_details
        } else if achievement_overview {
            labels.hint_achievements
        } else if gallery {
            labels.hint_gallery
        } else {
            labels.hint_tree
        },
        32,
        132,
        660,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.walk_tab,
        (700, 128, 292, 30),
        false,
    );
    progress_rect(renderer, transform, (32, 162, 960, 1), (70, 79, 59));
}

fn render_progress_achievements(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    views: &[ScrollView; 5],
) {
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");
    let mut earned = graph.lifetime_achievements.earned();
    earned.union_with(graph.campaign_achievements.earned());
    let card_width = (views[AWARDS_VIEW].content_width() - 48) / 2;
    for (index, badge) in crate::achievement_hud::permanent_badge_presentations(earned)
        .skip(views[AWARDS_VIEW].offset() * 2)
        .take(4)
        .enumerate()
    {
        let x = 32 + index as i32 % 2 * (card_width + 32);
        let y = 176 + index as i32 / 2 * 236;
        progress_rect(renderer, transform, (x, y, card_width, 220), (12, 20, 13));
        let current = graph.campaign_achievements.get(badge.id);
        let archived = graph.lifetime_achievements.get(badge.id);
        draw_achievement_badge_icon(
            renderer,
            badge.id,
            badge.earned,
            transform.origin_x + x + 10,
            transform.origin_y + y + 8,
        );
        progress_text(
            renderer,
            font,
            transform,
            &badge.label,
            x + 38,
            y + 6,
            card_width - 54,
        );
        progress_text(
            renderer,
            font,
            transform,
            permanent_achievement_status(current, archived),
            x + 38,
            y + 40,
            card_width - 54,
        );
        use robin_engine::achievement::AchievementId;
        // TODO: Localize these descriptions with the campaign manager labels.
        let requirement = match badge.id {
            AchievementId::CleanHands => {
                "Complete one campaign, winning every required mission without causing a death. Deaths caused by NPCs also count if enabled."
            }
            AchievementId::Ghost => {
                "Complete one campaign, winning every required mission without any gang member being seen by a living enemy."
            }
            AchievementId::PileOBones => {
                "Have at least 10 people knocked out, tied, netted, carried, or dead in one building at once, then win the mission."
            }
            _ => badge.id.description(),
        };
        let wrapped = layout::wrap_text_for_box_font(font, requirement, card_width - 32, 4);
        for (line, text) in wrapped.lines.iter().enumerate() {
            progress_text(
                renderer,
                font,
                transform,
                &text.text,
                x + 16,
                y + 78 + line as i32 * 23,
                card_width - 32,
            );
        }
        progress_text(
            renderer,
            font,
            transform,
            &current_achievement_status(current),
            x + 16,
            y + 190,
            card_width - 32,
        );
    }
    progress_text(
        renderer,
        font,
        transform,
        "Earned achievements stay with this player when you load an older save.",
        32,
        656,
        960,
    );
    progress_text(
        renderer,
        font,
        transform,
        "Campaign awards cannot combine missions from different playthroughs.",
        32,
        686,
        960,
    );
    progress_text(
        renderer,
        font,
        transform,
        "PgUp/PgDn or wheel: browse   A: missions   Esc: back",
        356,
        722,
        476,
    );
    views[AWARDS_VIEW].draw_skin(renderer, transform, &assets.scrollbar);
}

fn render_progress_cards(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    view: ProgressViewState,
    labels: &CampaignLabels,
    views: &[ScrollView; 5],
    card_offset: usize,
) {
    let ProgressViewState {
        selected,
        presentation,
        ..
    } = view;
    let gallery = presentation == CampaignPresentationMode::SherwoodMuseum;
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");
    if presentation == CampaignPresentationMode::ProgressTree {
        for (_, child, rect) in visible_progress_cards(graph, presentation, selected, card_offset) {
            let (x, y, _, h) = rect;
            for &parent in &child.prerequisite_nodes {
                let (px, py, pw, ph) =
                    progress_node_rect_scrolled(graph, presentation, selected, parent, card_offset);
                // Off-screen dependencies end at the viewport edge, never over the header/details.
                renderer.render_gpu_line(
                    transform.origin_x + (px + pw).clamp(32, 992),
                    transform.origin_y + (py + ph / 2).clamp(170, 472),
                    transform.origin_x + x,
                    transform.origin_y + y + h / 2,
                    [114, 111, 74],
                );
            }
        }
    }
    for (index, entry, rect) in visible_progress_cards(graph, presentation, selected, card_offset) {
        let (x, y, w, h) = rect;
        let (status, mut color) = match entry.state {
            MissionProgressState::Completed => (labels.completed, (102, 157, 101)),
            MissionProgressState::Available => (labels.available, (193, 163, 78)),
            MissionProgressState::InProgress => (labels.in_progress, (193, 163, 78)),
            MissionProgressState::Lost => (labels.lost, (174, 102, 81)),
            MissionProgressState::Expired => (labels.expired, (139, 121, 103)),
            MissionProgressState::Locked => (labels.locked, (99, 112, 101)),
        };
        if gallery {
            color = if entry.lifetime_win_count != 0 {
                (102, 157, 101)
            } else if entry.lifetime_attempt_count != 0 {
                (193, 163, 78)
            } else {
                (99, 112, 101)
            };
        }
        if index == selected {
            progress_rect(
                renderer,
                transform,
                (x - 2, y - 2, w + 4, h + 4),
                (194, 165, 88),
            );
        }
        progress_rect(
            renderer,
            transform,
            rect,
            if index == selected {
                (30, 40, 19)
            } else {
                (12, 20, 14)
            },
        );
        progress_rect(renderer, transform, (x, y, 3, h), color);
        let wrap = layout::wrap_text_for_box_font(font, &entry.name, w - 20, 2);
        for (line, mut text) in wrap.lines.into_iter().enumerate() {
            if line == 1 && !wrap.remaining.is_empty() {
                text.text.push_str("...");
            }
            progress_text(
                renderer,
                font,
                transform,
                &text.text,
                x + 10,
                y + 10 + line as i32 * 23,
                w - 20,
            );
        }
        let kind = match entry.kind {
            MissionKind::CampaignEvent => labels.kind_event_short,
            MissionKind::Unavailable => labels.kind_archived,
            kind => labels.kind(kind),
        };
        let status = if gallery {
            if entry.lifetime_attempt_count == 0 {
                format!("{kind} / {}", labels.kind_unplayed)
            } else {
                format!("{kind} / {} {}", entry.lifetime_win_count, labels.wins)
            }
        } else {
            format!("{kind} / {status}")
        };
        progress_text(renderer, font, transform, &status, x + 10, y + 62, w - 20);
    }
    views[if gallery { GALLERY_VIEW } else { TREE_VIEW }].draw_skin(
        renderer,
        transform,
        &assets.scrollbar,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.previous,
        (32, 490, 176, 36),
        false,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.next,
        (816, 490, 176, 36),
        false,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.details,
        (588, 490, 216, 36),
        false,
    );
    progress_button(
        renderer,
        font,
        transform,
        labels.leaderboard,
        (222, 490, 352, 36),
        false,
    );
}

fn render_progress_summary(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    view: ProgressViewState,
    labels: &CampaignLabels,
) {
    let ProgressViewState {
        selected,
        presentation,
        show_achievement_badges,
        browsing,
        ..
    } = view;
    let node = &graph.nodes[selected];
    let gallery = presentation == CampaignPresentationMode::SherwoodMuseum;
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");
    progress_rect(renderer, transform, (32, 534, 960, 1), (91, 94, 67));
    progress_text(
        renderer,
        font,
        transform,
        &format!("{} / {}", node.name, labels.kind(node.kind)),
        32,
        550,
        960,
    );
    let mut record = format!(
        "{}: {} / {}: {}",
        labels.all_attempts, node.lifetime_attempt_count, labels.wins, node.lifetime_win_count
    );
    if let Some(seconds) = node.best.fastest_win_seconds {
        record.push_str(&format!(
            " / {}: {}m {:02}s",
            labels.best,
            seconds / 60,
            seconds % 60
        ));
    }
    if let Some(score) = node.best.highest_score {
        record.push_str(&format!(" / {}: {score}", labels.score));
    }
    let stats = if gallery {
        record
    } else {
        format!(
            "{}: {} / {}: {} / {}: {}",
            labels.current_campaign,
            labels.status(node.state),
            labels.attempts,
            node.attempt_count,
            labels.wins,
            node.win_count
        )
    };
    progress_text(renderer, font, transform, &stats, 32, 590, 960);
    progress_text(
        renderer,
        font,
        transform,
        node.description
            .as_deref()
            .or(node.briefing.as_deref())
            .unwrap_or(labels.no_description),
        32,
        616,
        960,
    );
    if show_achievement_badges && node.kind.is_field_mission() {
        for (index, badge) in crate::achievement_hud::mission_badge_presentations(
            if gallery {
                node.badges
            } else {
                node.campaign_badges
            },
            node.available_badges,
            |_| None,
        )
        .enumerate()
        {
            let x = 32 + index as i32 % 4 * 242;
            let y = 650 + index as i32 / 4 * 24;
            draw_achievement_badge_icon(
                renderer,
                badge.id,
                badge.earned,
                transform.origin_x + x,
                transform.origin_y + y,
            );
            progress_text(
                renderer,
                font,
                transform,
                &format!(
                    "{}: {}",
                    badge.label,
                    if badge.earned {
                        labels.earned
                    } else {
                        labels.not_earned
                    }
                ),
                x + 18,
                y,
                218,
            );
        }
    }
    let action = if browsing {
        labels.browse_only
    } else if node.history_replay {
        labels.practice_replay
    } else if node.selectable {
        labels.inspect_mission
    } else {
        labels.view_details
    };
    progress_text(renderer, font, transform, action, 356, 722, 476);
    if !browsing && node.selectable {
        progress_button(
            renderer,
            font,
            transform,
            labels.inspect,
            (840, 712, 152, 40),
            false,
        );
    }
    if graph.cyclic_prerequisites {
        progress_text(
            renderer,
            font,
            transform,
            "Cyclic prerequisites",
            544,
            132,
            448,
        );
    }
}

/// The freely walkable world-space Hall of Deeds. Exhibits are projected map
/// positions, not grid cards; the camera follows the visitor and only the
/// exhibits inside the viewport are drawn. Inspecting is proximity-based and
/// opens the same mission-details screen used by the modal gallery.
fn render_walkable_hall(
    renderer: &mut Renderer,
    transform: MenuTransform,
    graph: &CampaignProgressGraph,
    assets: &CampaignMapAssets,
    view: ProgressViewState,
    labels: &CampaignLabels,
    layout: &WorldHallLayout,
    walker: WorldHallWalker,
    camera: ViewportState,
) {
    render_progress_header(renderer, transform, graph, assets, view, labels);
    let font = assets
        .progress_font
        .as_ref()
        .expect("campaign manager needs a readable font");
    progress_rect(
        renderer,
        transform,
        (
            HALL_ORIGIN_X - 2,
            HALL_ORIGIN_Y - 2,
            HALL_VIEW_W + 4,
            HALL_VIEW_H + 4,
        ),
        (157, 137, 81),
    );
    progress_rect(
        renderer,
        transform,
        (HALL_ORIGIN_X, HALL_ORIGIN_Y, HALL_VIEW_W, HALL_VIEW_H),
        (6, 13, 8),
    );
    // A projected floor grid makes the camera motion legible without any
    // mission asset dependency.
    for x in (0..=layout.size.x as i32).step_by(120) {
        let top = camera.map_to_screen(engine_coordinates::MapPoint::new(x as f32, 0.0));
        let bottom =
            camera.map_to_screen(engine_coordinates::MapPoint::new(x as f32, layout.size.y));
        if let (Some(top), Some(bottom)) = (top, bottom) {
            renderer.render_gpu_line(
                transform.origin_x + HALL_ORIGIN_X + top.x as i32,
                transform.origin_y + HALL_ORIGIN_Y + top.y as i32,
                transform.origin_x + HALL_ORIGIN_X + bottom.x as i32,
                transform.origin_y + HALL_ORIGIN_Y + bottom.y as i32,
                [24, 37, 24],
            );
        }
    }
    for y in (0..=layout.size.y as i32).step_by(120) {
        let left = camera.map_to_screen(engine_coordinates::MapPoint::new(0.0, y as f32));
        let right =
            camera.map_to_screen(engine_coordinates::MapPoint::new(layout.size.x, y as f32));
        if let (Some(left), Some(right)) = (left, right) {
            renderer.render_gpu_line(
                transform.origin_x + HALL_ORIGIN_X + left.x as i32,
                transform.origin_y + HALL_ORIGIN_Y + left.y as i32,
                transform.origin_x + HALL_ORIGIN_X + right.x as i32,
                transform.origin_y + HALL_ORIGIN_Y + right.y as i32,
                [24, 37, 24],
            );
        }
    }
    let nearby = layout.exhibit_at(walker.position);
    for exhibit in &layout.exhibits {
        let Some(node) = graph.nodes.get(exhibit.node_index) else {
            continue;
        };
        let Some(point) = camera.map_to_screen(exhibit.position) else {
            continue;
        };
        let x = HALL_ORIGIN_X + point.x as i32;
        let y = HALL_ORIGIN_Y + point.y as i32;
        let color = if node.lifetime_win_count != 0 {
            (102, 157, 101)
        } else if node.lifetime_attempt_count != 0 {
            (193, 163, 78)
        } else {
            (99, 112, 101)
        };
        let highlighted =
            Some(exhibit.node_index) == nearby || Some(exhibit.node_index) == Some(view.selected);
        progress_rect(
            renderer,
            transform,
            (x - 84, y - 32, 168, 64),
            if highlighted {
                (30, 40, 19)
            } else {
                (12, 20, 14)
            },
        );
        progress_rect(renderer, transform, (x - 84, y - 32, 4, 64), color);
        progress_text(renderer, font, transform, &node.name, x - 76, y - 28, 150);
        progress_text(
            renderer,
            font,
            transform,
            &format!("{} / {}", labels.kind(node.kind), labels.status(node.state)),
            x - 76,
            y + 2,
            150,
        );
    }
    if layout.exhibits.is_empty() {
        progress_text(
            renderer,
            font,
            transform,
            labels.hall_no_exhibits,
            48,
            200,
            900,
        );
    }
    // The visitor is drawn last so plinths never cover them.
    if let Some(point) = camera.map_to_screen(walker.position) {
        let x = transform.origin_x + HALL_ORIGIN_X + point.x as i32;
        let y = transform.origin_y + HALL_ORIGIN_Y + point.y as i32;
        renderer.render_gpu_rect(x - 7, y - 14, 14, 14, [245, 210, 95, 255]);
        renderer.render_gpu_rect(x - 4, y, 8, 14, [194, 165, 88, 255]);
    }
    progress_text(
        renderer,
        font,
        transform,
        labels.hall_walk_hint,
        32,
        722,
        700,
    );
    if let Some(index) = nearby {
        let name = graph
            .nodes
            .get(index)
            .map(|node| node.name.as_str())
            .unwrap_or("");
        let availability = graph
            .nodes
            .get(index)
            .map(|node| {
                if node.selectable {
                    labels.ready
                } else if node.history_replay {
                    labels.completed_replay
                } else {
                    labels.locked
                }
            })
            .unwrap_or(labels.locked);
        progress_text(
            renderer,
            font,
            transform,
            &format!(
                "{}: {} ({}) / {}",
                labels.hall_near, name, availability, labels.hall_enter
            ),
            650,
            722,
            342,
        );
    } else {
        progress_text(renderer, font, transform, labels.hall_exit, 700, 722, 292);
    }
}

fn render_achievement_aggregation_summary(
    renderer: &mut Renderer,
    transform: MenuTransform,
    scope_label: &str,
    summary: robin_engine::achievement::AchievementAggregationSummary,
    font: &Font,
    y: i32,
) {
    let (earned, total) = crate::achievement_hud::permanent_achievement_counts(summary);
    layout::render_text_virt_font(
        renderer,
        font,
        transform,
        &format!("{scope_label}: {earned}/{total} achievements earned"),
        25,
        y,
    );
}

/// Small code-native fallback icons. Stable badge icon keys remain available
/// to future asset packs without coupling campaign data to presentation art.
fn draw_achievement_badge_icon(
    renderer: &mut Renderer,
    id: robin_engine::achievement::AchievementId,
    earned: bool,
    x: i32,
    y: i32,
) {
    let color = if earned {
        Renderer::create_color_16(245, 210, 95)
    } else {
        Renderer::create_color_16(92, 82, 68)
    };
    use robin_engine::achievement::AchievementId;
    match id {
        AchievementId::CleanHands => {
            renderer.draw_rect_outline_screen(x + 3, y + 5, x + 9, y + 12, color);
            for finger in 0..4 {
                renderer.draw_line_screen(
                    x + 2 + finger * 2,
                    y + 5,
                    x + 2 + finger * 2,
                    y + 1 + (finger & 1),
                    color,
                );
            }
        }
        AchievementId::Ghost => {
            renderer.draw_rect_outline_screen(x + 2, y + 3, x + 10, y + 11, color);
            renderer.draw_line_screen(x + 2, y + 11, x + 4, y + 9, color);
            renderer.draw_line_screen(x + 4, y + 9, x + 6, y + 11, color);
            renderer.draw_line_screen(x + 6, y + 11, x + 8, y + 9, color);
            renderer.render_gpu_rect(x + 4, y + 5, 1, 1, [245, 225, 160, 255]);
            renderer.render_gpu_rect(x + 8, y + 5, 1, 1, [245, 225, 160, 255]);
        }
        AchievementId::PileOBones => {
            renderer.draw_line_screen(x + 1, y + 2, x + 11, y + 11, color);
            renderer.draw_line_screen(x + 11, y + 2, x + 1, y + 11, color);
            renderer.render_gpu_rect(x, y + 1, 3, 3, [245, 225, 160, 255]);
            renderer.render_gpu_rect(x + 10, y + 10, 3, 3, [245, 225, 160, 255]);
        }
        _ => {
            renderer.draw_rect_outline_screen(x + 2, y + 5, x + 11, y + 12, color);
            renderer.draw_line_screen(x + 1, y + 5, x + 6, y + 1, color);
            renderer.draw_line_screen(x + 6, y + 1, x + 12, y + 5, color);
            renderer.draw_rect_outline_screen(x + 5, y + 8, x + 8, y + 12, color);
        }
    }
}

fn load_recording_links(
    index: &crate::mission_replays::RecordingIndex,
    graph: &mut CampaignProgressGraph,
) {
    for play in graph.nodes.iter_mut().flat_map(|node| &mut node.plays) {
        play.recording = play.campaign_run_id.and_then(|run| {
            index.find(
                play.attempt.key(run),
                play.attempt.completed_at_unix_seconds(),
            )
        });
    }
}

fn load_campaign_descriptions(
    application: &ApplicationContext,
    graph: &mut CampaignProgressGraph,
    text: &mut ResourceManager,
    shipping: Option<&assets_shipping_datadir::ShippingDatadir>,
) {
    for node in &mut graph.nodes {
        // Scripted events reuse field-mission resource slots, which can contain
        // unrelated narrative (the epilogue points at an unused ambush).
        if !node.kind.is_field_mission() {
            continue;
        }

        let Some(descriptor) =
            crate::mission_descriptors::for_presentation(application, shipping, node.mission_id)
        else {
            continue; // Optional content: leave absence explicit, never invent story text.
        };
        for (index, target) in [(1, &mut node.description), (2, &mut node.briefing)] {
            match text.get_string(descriptor.mission_description.text_table_id, index) {
                Ok(value)
                    if !value.trim().is_empty()
                        && !value.trim().eq_ignore_ascii_case("NOTUSED") =>
                {
                    *target = Some(value.to_owned())
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(
                    mission_id = node.mission_id,
                    index,
                    "Campaign description text unavailable: {error}"
                ),
            }
        }
    }
}

const DETAIL_VISIBLE_LINES: usize = 16;

fn detail_lines<'a>(
    node: &'a crate::campaign_progress::CampaignProgressNode,
    font: &'a Font,
    width: i32,
    labels: &'a CampaignLabels,
) -> impl Iterator<Item = String> + 'a {
    detail_sections(node, labels).flat_map(move |text| {
        let blank_line = text.is_empty().then(String::new);
        let wrapped = (!text.is_empty())
            .then(|| layout::wrap_text_for_box_font(font, text, width, usize::MAX));
        blank_line.into_iter().chain(
            wrapped
                .into_iter()
                .flat_map(|wrapped| wrapped.lines)
                .map(|line| line.text),
        )
    })
}

fn detail_sections<'a>(
    node: &'a crate::campaign_progress::CampaignProgressNode,
    labels: &'a CampaignLabels,
) -> impl Iterator<Item = &'a str> + 'a {
    let requirements = std::iter::once(labels.offered_here)
        .filter(move |_| node.availability_notes.is_empty())
        .chain(node.availability_notes.iter().map(String::as_str));
    std::iter::once(labels.entry_requirements)
        .chain(requirements)
        .chain([
            "",
            labels.mission_briefing,
            node.briefing
                .as_deref()
                .or(node.description.as_deref())
                .unwrap_or(labels.briefing_missing),
        ])
}

/// Watch control for the selected play: its label and whether it is active.
/// A build with no playback must never offer Watch, even if a recording link
/// is somehow present; the reachable no-recording case keeps its honest label.
fn watch_replay_control(has_recording: bool, playback_available: bool) -> (&'static str, bool) {
    match (has_recording, playback_available) {
        (true, true) => ("Watch replay", true),
        (true, false) => ("Replay unavailable", false),
        (false, _) => ("No recording", false),
    }
}

fn render_mission_details(
    renderer: &mut Renderer,
    transform: MenuTransform,
    node: &crate::campaign_progress::CampaignProgressNode,
    assets: &CampaignMapAssets,
    views: &[ScrollView; 5],
    selected_play: usize,
    labels: &CampaignLabels,
    status: &str,
    recording_index: Option<&crate::mission_replays::RecordingIndex>,
) {
    let font = assets.progress_font.as_ref().expect("mission details font");
    progress_text(renderer, font, transform, &node.name, 32, 180, 690);
    progress_button(
        renderer,
        font,
        transform,
        labels.leaderboard,
        (738, 176, 254, 36),
        false,
    );
    progress_text(
        renderer,
        font,
        transform,
        &format!("{} / {}", labels.kind(node.kind), labels.status(node.state)),
        32,
        218,
        512,
    );
    progress_rect(renderer, transform, (32, 254, 512, 408), (12, 20, 13));
    let text_view = &views[TEXT_VIEW];
    let lines = detail_lines(node, font, text_view.content_width() - 32, labels);
    let text_scroll = text_view.offset();
    for (row, text) in lines
        .skip(text_scroll)
        .take(DETAIL_VISIBLE_LINES)
        .enumerate()
    {
        progress_text(
            renderer,
            font,
            transform,
            &text,
            48,
            text_view.row_y(text_scroll + row) + 10,
            text_view.content_width() - 32,
        );
    }
    text_view.draw_skin(renderer, transform, &assets.scrollbar);
    progress_text(
        renderer,
        font,
        transform,
        &format!("{} ({})", labels.all_attempts, node.plays.len()),
        560,
        218,
        432,
    );
    if node.plays.is_empty() {
        progress_text(renderer, font, transform, labels.no_plays, 572, 280, 408);
    }
    let history_view = &views[HISTORY_VIEW];
    let history_scroll = history_view.offset();
    for (index, play) in node.plays.iter().enumerate().skip(history_scroll).take(5) {
        let y = 260 + (index - history_scroll) as i32 * 72;
        progress_rect(
            renderer,
            transform,
            (560, y, history_view.content_width(), 66),
            if index == selected_play {
                (43, 55, 31)
            } else {
                (12, 20, 13)
            },
        );
        let date = play
            .attempt
            .completed_at_unix_seconds()
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
            .map(|date| date.strftime("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| labels.date_unknown.to_owned());
        let duration = play
            .attempt
            .duration_seconds()
            .map(|s| format!("{}m {:02}s", s / 60, s % 60))
            .unwrap_or_else(|| labels.time_unknown.to_owned());
        let kind = match play.attempt.kind() {
            robin_engine::campaign_history::MissionAttemptKind::Campaign => labels.history_campaign,
            robin_engine::campaign_history::MissionAttemptKind::HistoryReplay => {
                labels.history_practice
            }
        };
        let enhanced = play
            .attempt
            .enhanced_encounter_marker()
            .map(|marker| format!(" / {marker}"))
            .unwrap_or_default();
        progress_text(
            renderer,
            font,
            transform,
            &format!(
                "{:?} / {duration} / {kind}{enhanced}",
                play.attempt.outcome()
            ),
            572,
            y + 6,
            history_view.content_width() - 24,
        );
        progress_text(
            renderer,
            font,
            transform,
            &format!(
                "{} / {}",
                date,
                play.recording
                    .as_deref()
                    .and_then(|path| recording_index.map(|index| index.submission_info(path)))
                    .map(|info| if info.url.is_some() {
                        labels.submitted
                    } else if info.can_submit {
                        labels.not_submitted
                    } else {
                        labels.see_status
                    })
                    .unwrap_or(labels.no_recording)
            ),
            572,
            y + 36,
            history_view.content_width() - 24,
        );
    }
    let (watch_label, can_watch) = watch_replay_control(
        node.plays
            .get(selected_play)
            .is_some_and(|play| play.recording.is_some()),
        crate::mission_replays::replay_playback_available(),
    );
    progress_button(
        renderer,
        font,
        transform,
        watch_label,
        (560, 630, 208, 36),
        can_watch,
    );
    let info = node
        .plays
        .get(selected_play)
        .and_then(|play| play.recording.as_deref())
        .and_then(|path| recording_index.map(|index| index.submission_info(path)));
    let can_submit = info.as_ref().is_some_and(|info| info.can_submit)
        && node.plays.get(selected_play).is_some_and(|play| {
            play.attempt.outcome() == robin_engine::campaign_history::MissionAttemptOutcome::Won
        });
    progress_button(
        renderer,
        font,
        transform,
        if info.as_ref().is_some_and(|info| info.url.is_some()) {
            "Open online (S)"
        } else {
            "Submit (S)"
        },
        (780, 630, 212, 36),
        can_submit || info.as_ref().is_some_and(|info| info.url.is_some()),
    );
    if let Some(info) = info {
        progress_text(renderer, font, transform, &info.message, 356, 680, 636);
    }
    history_view.draw_skin(renderer, transform, &assets.scrollbar);
    progress_text(
        renderer,
        font,
        transform,
        if status.is_empty() {
            "Scroll over either column / PgUp/PgDn: scroll / Up/Down: plays / Enter: watch"
        } else {
            status
        },
        356,
        722,
        476,
    );
}

/// Pin priority for one location: an offered mission outranks a replayable
/// one, which outranks a locked one. Earlier missions win ties.
fn availability_rank(availability: MissionAvailability) -> u8 {
    match availability {
        MissionAvailability::Ready => 0,
        MissionAvailability::Completed => 1,
        MissionAvailability::Locked => 2,
    }
}

/// Choose the mission a map pin stands for: the campaign's own answer for
/// this location, preferring what the player can do with it now.
fn campaign_map_pin(
    campaign: &Campaign,
    profiles: &engine_profiles::ProfileManager,
    location: MissionLocation,
) -> Option<(usize, MissionAvailability)> {
    let mut pin: Option<(usize, MissionAvailability)> = None;
    for (mission_idx, mission) in campaign.missions.iter().enumerate() {
        let profile = mission.profile(profiles);
        if profile.location != location {
            continue;
        }
        // Descriptor slots with no playable map stay off the map exactly like
        // they stay out of the progress tree; only recorded results keep them.
        if MissionKind::for_profile(profile) == MissionKind::Unavailable
            && mission.attempt_history().attempts().is_empty()
            && !mission.is_done()
        {
            continue;
        }
        let availability = MissionAvailability::derive(campaign, mission_idx);
        let better = pin.is_none_or(|(_, current)| {
            availability_rank(availability) < availability_rank(current)
        });
        if better {
            pin = Some((mission_idx, availability));
        }
    }
    pin
}

fn campaign_map_items(
    campaign: &Campaign,
    profiles: &engine_profiles::ProfileManager,
    lifetime: Option<&robin_engine::campaign_history::ProfileCampaignHistory>,
    mut presentation: impl FnMut(&engine_profiles::MissionProfile) -> (String, String),
) -> Vec<CampaignMapItem> {
    let mut items = Vec::new();
    for loc_idx in 0..LOCATION_POSITIONS.len() {
        let Some(location) = mission_location_from_index(loc_idx) else {
            continue;
        };
        if matches!(
            location,
            MissionLocation::Nowhere | MissionLocation::Sherwood
        ) {
            continue;
        }
        let Some((mission_idx, availability)) = campaign_map_pin(campaign, profiles, location)
        else {
            continue;
        };
        let mission = &campaign.missions[mission_idx];
        let profile = mission.profile(profiles);
        let (name, description) = presentation(profile);
        let remaining_lifetime = u32::from(profile.life_time)
            .saturating_sub(u32::from(mission.age))
            .saturating_sub(1);
        items.push(CampaignMapItem {
            loc_idx,
            mission_idx,
            location,
            name,
            description,
            remaining_lifetime,
            show_blazons: mission.requires_blazons(profiles),
            achievement_badges: crate::achievement_hud::mission_badge_presentations(
                crate::campaign_progress::combined_mission_badges(
                    mission.achievement_badges(),
                    profile.id,
                    lifetime,
                ),
                robin_engine::achievement::available_mission_badges(profile, profiles),
                |_| None,
            )
            .collect(),
            availability,
            blinking: mission.age == profile.life_time.saturating_sub(1),
        });
    }
    items
}

/// Whether a classic-map pin may be interacted with at all. Locked missions
/// keep their dimmed artwork, but are inert: no hover highlight, no tooltip,
/// no click claim — nothing a pointer can act on or read.
fn pin_is_interactive(item: &CampaignMapItem) -> bool {
    item.availability.starts_mission()
}

fn build_campaign_frame(
    items: &[CampaignMapItem],
    campaign_map: &CampaignMapState,
    assets: &CampaignMapAssets,
) -> FrameWnd {
    let mut frame = FrameWnd::new(
        "Campaign Map",
        ScreenBBox::from_coords(0.0, 0.0, 629.0, 480.0),
        0,
    );
    frame.set_frame_id(resource_ids::RHID_CAMPAIGN_MAP as u32);
    frame.add_widget_absolute(widget_bridge::make_picture_with_resource(
        MAP_BACKGROUND_WIDGET_ID,
        resource_ids::RHID_CAMPAIGN_MAP,
        0,
        0,
        MAP_W,
        MAP_H,
    ));
    frame.add_widget_absolute(widget_bridge::make_label(
        STATUS_WIDGET_ID,
        &campaign_map.status_text,
        100,
        460,
        440,
        20,
    ));

    for (i, visible) in campaign_map
        .attack_arrows_visible
        .iter()
        .copied()
        .enumerate()
    {
        if visible {
            let (x, y) = ATTACK_POSITIONS[i];
            let Some(surface) = assets.attacks[i] else {
                continue;
            };
            frame.add_widget_absolute(widget_bridge::make_picture_with_resource(
                ATTACK_WIDGET_ID_BASE + i as u32,
                ATTACK_RESOURCE_IDS[i],
                x,
                y,
                surface.width,
                surface.height,
            ));
        }
    }

    for (loc_idx, loc) in campaign_map.locations.iter().enumerate() {
        if loc.show_flag
            && let Some(surface) = assets.flag
        {
            let (x, y) = FLAG_POSITIONS[loc_idx];
            frame.add_widget_absolute(widget_bridge::make_picture_with_resource(
                FLAG_WIDGET_ID_BASE + loc_idx as u32,
                resource_ids::RHID_RICHARD_FLAG,
                x,
                y,
                surface.width,
                surface.height,
            ));
        }
        if loc.show_blazon {
            let (resource_id, surface) = if matches!(
                mission_location_from_index(loc_idx),
                Some(MissionLocation::Cross1 | MissionLocation::Cross2 | MissionLocation::Cross3)
            ) {
                (resource_ids::RHID_MINI_BLAZON, assets.mini_blazon)
            } else {
                (resource_ids::RHID_MAXI_BLAZON, assets.maxi_blazon)
            };
            if let Some(surface) = surface {
                let (x, y) = BLAZON_POSITIONS[loc_idx];
                frame.add_widget_absolute(widget_bridge::make_picture_with_resource(
                    BLAZON_WIDGET_ID_BASE + loc_idx as u32,
                    resource_id,
                    x,
                    y,
                    surface.width,
                    surface.height,
                ));
            }
        }
    }

    for item in items {
        let (x, y) = LOCATION_POSITIONS[item.loc_idx];
        let (w, h) = assets.locations[item.loc_idx]
            .map(|s| (s.width.max(18), s.height.max(18)))
            .unwrap_or((24, 24));
        frame.add_widget_absolute(widget_bridge::make_button_with_resource(
            item.loc_idx as u32,
            "",
            pin_is_interactive(item),
            LOCATION_RESOURCE_IDS[item.loc_idx],
            x as i32,
            y as i32,
            w,
            h,
        ));
    }

    if items.is_empty() {
        let (w, h) = assets
            .close
            .map(|s| (s.width.max(21), s.height.max(21)))
            .unwrap_or((21, 21));
        frame.add_widget_absolute(widget_bridge::make_button_with_resource(
            CLOSE_WIDGET_ID,
            "",
            true,
            resource_ids::RHID_CAMPAIGN_MAP_CLOSE,
            574,
            5,
            w,
            h,
        ));
    }

    frame
}

fn render_campaign_map(
    renderer: &mut Renderer,
    transform: MenuTransform,
    campaign: &Campaign,
    profiles: &engine_profiles::ProfileManager,
    resources: Option<&IngameMenuResources>,
    state: &CampaignMapModalState,
) {
    let items = &state.items;
    let selected = state.selected_classic;
    let assets = &state.assets;
    let input = &state.input;
    let frame = &state.frame;
    let show_achievement_badges = state.show_achievement_badges;
    let campaign_achievements = campaign.achievement_aggregation(profiles);
    let lifetime_achievements = state.lifetime_achievements;
    if assets.background.is_none() {
        renderer.render_gpu_rect(
            transform.origin_x,
            transform.origin_y,
            MAP_W,
            MAP_H,
            [52, 43, 27, 255],
        );
        renderer.draw_rect_outline_screen(
            transform.origin_x,
            transform.origin_y,
            transform.origin_x + MAP_W,
            transform.origin_y + MAP_H,
            Renderer::create_color_16(180, 150, 90),
        );
    }

    widget_bridge::draw_frame_bitmap_widgets(renderer, transform, frame, |resource_id, sub_id| {
        campaign_surface_for_resource(assets, resource_id, sub_id)
    });

    let blink_visible = marker_blink_on(crate::window::process_uptime_us());
    for item in items {
        let (x, y) = LOCATION_POSITIONS[item.loc_idx];
        let focused = pin_is_interactive(item)
            && frame
                .widget(item.loc_idx as u32)
                .is_some_and(|w| w.base().state != UiState::Default);
        if let Some(surface) = assets.locations[item.loc_idx] {
            if focused {
                renderer.draw_rect_outline_screen(
                    transform.origin_x + x as i32 - 4,
                    transform.origin_y + y as i32 - 4,
                    transform.origin_x + x as i32 + surface.width + 4,
                    transform.origin_y + y as i32 + surface.height + 4,
                    Renderer::create_color_16(255, 230, 90),
                );
            }
            if item.blinking && blink_visible {
                renderer.draw_rect_outline_screen(
                    transform.origin_x + x as i32 - 3,
                    transform.origin_y + y as i32 - 3,
                    transform.origin_x + x as i32 + surface.width + 3,
                    transform.origin_y + y as i32 + surface.height + 3,
                    Renderer::create_color_16(255, 240, 120),
                );
            }
            draw_availability_marker(
                renderer,
                transform,
                x as i32,
                y as i32,
                surface.width,
                surface.height,
                item.availability,
            );
        } else {
            draw_marker(
                renderer,
                transform,
                x as i32,
                y as i32,
                item.blinking,
                blink_visible,
            );
            draw_availability_marker(
                renderer,
                transform,
                x as i32,
                y as i32,
                24,
                24,
                item.availability,
            );
        }
    }

    if let Some(item) = items.get(selected).filter(|item| pin_is_interactive(item)) {
        draw_selection(renderer, transform, item.loc_idx, &assets.locations);
        render_tooltip(
            renderer,
            transform,
            TooltipView {
                campaign,
                profiles,
                item,
                assets,
                resources,
                input,
                show_achievement_badges,
            },
        );
    } else {
        draw_close_button(renderer, transform, assets, frame);
    }

    if let Some(font) = assets.font.as_ref() {
        widget_bridge::draw_frame_labels(renderer, transform, frame, font, TextAlign::Center);
        layout::render_text_virt_font(renderer, font, transform, "Tab: History & Practice", 18, 12);
        if show_achievement_badges {
            render_achievement_aggregation_summary(
                renderer,
                transform,
                "Campaign",
                campaign_achievements,
                font,
                28,
            );
            render_achievement_aggregation_summary(
                renderer,
                transform,
                "Lifetime",
                lifetime_achievements,
                font,
                60,
            );
        }
    }
}

/// Borrowed inputs of the classic-map mission tooltip.
// Not serde: a per-frame view over live renderer-side state, never persisted.
struct TooltipView<'a> {
    campaign: &'a Campaign,
    profiles: &'a engine_profiles::ProfileManager,
    item: &'a CampaignMapItem,
    assets: &'a CampaignMapAssets,
    resources: Option<&'a IngameMenuResources>,
    input: &'a ModalInputState,
    show_achievement_badges: bool,
}

fn render_tooltip(renderer: &mut Renderer, transform: MenuTransform, view: TooltipView<'_>) {
    let TooltipView {
        campaign,
        profiles,
        item,
        assets,
        resources,
        input,
        show_achievement_badges,
    } = view;
    let Some(font) = resources
        .and_then(IngameMenuResources::popup_font_any)
        .or(assets.font.as_ref())
    else {
        return;
    };

    let short_desc = ShortMissionDescriptionWindow::new(
        campaign,
        profiles,
        item,
        input,
        transform,
        (
            renderer.screen_width() as i32,
            renderer.screen_height() as i32,
        ),
        assets,
        show_achievement_badges,
    );
    let tooltip_height = if show_achievement_badges { 344 } else { 100 };

    if assets.tooltip_bg.is_none() {
        renderer.render_gpu_rect(
            transform.origin_x + short_desc.x,
            transform.origin_y + short_desc.y,
            220,
            tooltip_height,
            [42, 32, 18, 235],
        );
        renderer.draw_rect_outline_screen(
            transform.origin_x + short_desc.x,
            transform.origin_y + short_desc.y,
            transform.origin_x + short_desc.x + 220,
            transform.origin_y + short_desc.y + tooltip_height,
            Renderer::create_color_16(210, 180, 110),
        );
    }

    if show_achievement_badges {
        // The shipped tooltip bitmap is only 100 pixels tall. Extend it with
        // a neutral panel for the mission badge catalogue.
        renderer.render_gpu_rect(
            transform.origin_x + short_desc.x,
            transform.origin_y + short_desc.y + 98,
            220,
            246,
            [42, 32, 18, 235],
        );
    }

    widget_bridge::draw_frame_bitmap_widgets(
        renderer,
        transform,
        &short_desc.frame,
        |resource_id, sub_id| match resource_id {
            resource_ids::RHID_SHORT_MISSION_DESCRIPTION => assets.tooltip_bg,
            resource_ids::RHID_MISSION_LIFETIME => assets.lifetime.get(sub_id as usize).copied()?,
            _ => None,
        },
    );
    widget_bridge::draw_frame_labels(
        renderer,
        transform,
        &short_desc.frame,
        font,
        TextAlign::Left,
    );

    if item.show_blazons
        && let Some(resources) = resources
        && let Some(state) = &short_desc.blazons
    {
        blazon_set::render(
            renderer,
            transform,
            resources,
            state,
            short_desc.x,
            short_desc.y,
        );
    }

    if show_achievement_badges {
        for (index, badge) in item.achievement_badges.iter().enumerate() {
            let x = short_desc.x + 8;
            let y = short_desc.y + 104 + index as i32 * 24;
            draw_achievement_badge_icon(
                renderer,
                badge.id,
                badge.earned,
                transform.origin_x + x,
                transform.origin_y + y + 1,
            );
            let text = layout::wrap_text_for_box_font(font, &badge.label, 192, 1);
            if let Some(label) = text.lines.first() {
                layout::render_text_virt_font(renderer, font, transform, &label.text, x + 14, y);
            }
        }
    }
}

/// The tooltip body for an interactive pin: availability, then the mission
/// blurb. Locked pins are inert and never reach the tooltip at all.
fn short_description(item: &CampaignMapItem) -> String {
    format!("{}\n{}", item.availability.label(), item.description)
}

impl ShortMissionDescriptionWindow {
    const WIDTH: i32 = 220;

    /// Tooltip origin for the current pointer: 25 pixels down-right of it,
    /// slid back until the whole window is on screen. The map panel anchors
    /// the tooltip; it does not bound it.
    fn origin(
        transform: MenuTransform,
        screen: (i32, i32),
        pointer: (i32, i32),
        height: i32,
    ) -> (i32, i32) {
        layout::place_window_on_screen(
            transform,
            screen,
            (pointer.0 + 25, pointer.1 + 25),
            (Self::WIDTH, height),
        )
    }

    fn new(
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
        item: &CampaignMapItem,
        input: &ModalInputState,
        transform: MenuTransform,
        screen: (i32, i32),
        assets: &CampaignMapAssets,
        show_achievement_badges: bool,
    ) -> Self {
        let height = if show_achievement_badges { 344 } else { 100 };
        let (x, y) = Self::origin(
            transform,
            screen,
            (input.virt_x as i32, input.virt_y as i32),
            height,
        );

        let mut frame = FrameWnd::new(
            "Short mission description",
            ScreenBBox::from_coords(
                x as f32,
                y as f32,
                (x + Self::WIDTH) as f32,
                (y + height) as f32,
            ),
            0,
        );
        frame.add_widget_absolute(widget_bridge::make_picture_with_resource(
            SHORT_DESC_BG_WIDGET_ID,
            resource_ids::RHID_SHORT_MISSION_DESCRIPTION,
            x,
            y,
            220,
            100,
        ));
        let lifetime_idx = item.remaining_lifetime.min(4);
        let (life_w, life_h) = assets.lifetime[lifetime_idx as usize]
            .map(|s| (s.width, s.height))
            .unwrap_or((20, 20));
        frame.add_widget_absolute(widget_bridge::make_multi_picture_with_resource(
            SHORT_DESC_LIFETIME_WIDGET_ID,
            resource_ids::RHID_MISSION_LIFETIME,
            lifetime_idx,
            x + 9,
            y + 8,
            life_w,
            life_h,
        ));
        frame.add_widget_absolute(widget_bridge::make_label(
            SHORT_DESC_TEXT_WIDGET_ID,
            &short_description(item),
            x + 48,
            y + 5,
            167,
            75,
        ));

        let blazons = item.show_blazons.then(|| {
            blazon_set::build_for_mission(campaign, profiles, item.mission_idx, 5, 80, 210, 15, 0)
        });

        Self {
            frame,
            x,
            y,
            blazons,
        }
    }
}

fn draw_close_button(
    renderer: &mut Renderer,
    transform: MenuTransform,
    assets: &CampaignMapAssets,
    frame: &FrameWnd,
) {
    let hovered = frame
        .widget(CLOSE_WIDGET_ID)
        .is_some_and(|w| w.base().state != UiState::Default);
    if assets.close.is_none() {
        renderer.render_gpu_rect(
            transform.origin_x + 574,
            transform.origin_y + 5,
            21,
            21,
            [80, 45, 35, 255],
        );
    }
    if hovered {
        renderer.draw_rect_outline_screen(
            transform.origin_x + 573,
            transform.origin_y + 4,
            transform.origin_x + 596,
            transform.origin_y + 27,
            Renderer::create_color_16(255, 230, 90),
        );
    }
}

fn campaign_surface_for_resource(
    assets: &CampaignMapAssets,
    resource_id: i32,
    sub_id: u8,
) -> Option<MenuSurface> {
    match resource_id {
        resource_ids::RHID_CAMPAIGN_MAP => assets.background,
        resource_ids::RHID_MINI_BLAZON => assets.mini_blazon,
        resource_ids::RHID_MAXI_BLAZON => assets.maxi_blazon,
        resource_ids::RHID_RICHARD_FLAG => assets.flag,
        resource_ids::RHID_CAMPAIGN_MAP_CLOSE => assets.close,
        resource_ids::RHID_MISSION_LIFETIME => assets.lifetime.get(sub_id as usize).copied()?,
        id => LOCATION_RESOURCE_IDS
            .iter()
            .position(|&loc_id| loc_id == id)
            .and_then(|idx| assets.locations[idx])
            .or_else(|| {
                ATTACK_RESOURCE_IDS
                    .iter()
                    .position(|&attack_id| attack_id == id)
                    .and_then(|idx| assets.attacks[idx])
            }),
    }
}

fn draw_marker(
    renderer: &mut Renderer,
    transform: MenuTransform,
    x: i32,
    y: i32,
    blinking: bool,
    blink_visible: bool,
) {
    let sx = transform.origin_x + x;
    let sy = transform.origin_y + y;
    let color = if blinking {
        Renderer::create_color_16(255, 220, 80)
    } else {
        Renderer::create_color_16(220, 40, 40)
    };
    renderer.draw_line_screen(sx, sy - 8, sx + 8, sy, color);
    renderer.draw_line_screen(sx + 8, sy, sx, sy + 8, color);
    renderer.draw_line_screen(sx, sy + 8, sx - 8, sy, color);
    renderer.draw_line_screen(sx - 8, sy, sx, sy - 8, color);
    if blinking && blink_visible {
        renderer.draw_rect_outline_screen(
            sx - 11,
            sy - 11,
            sx + 11,
            sy + 11,
            Renderer::create_color_16(255, 240, 120),
        );
    }
}

fn draw_selection(
    renderer: &mut Renderer,
    transform: MenuTransform,
    loc_idx: usize,
    location_surfaces: &[Option<MenuSurface>; 10],
) {
    let (x, y) = LOCATION_POSITIONS[loc_idx];
    let (w, h) = location_surfaces[loc_idx]
        .map(|s| (s.width.max(18), s.height.max(18)))
        .unwrap_or((22, 22));
    let sx = transform.origin_x + x as i32 - 4;
    let sy = transform.origin_y + y as i32 - 4;
    renderer.draw_rect_outline_screen(
        sx,
        sy,
        sx + w + 8,
        sy + h + 8,
        Renderer::create_color_16(255, 230, 90),
    );
}

fn marker_blink_on(now_us: u64) -> bool {
    (now_us / 350_000).is_multiple_of(2)
}

/// Draw the pin's availability state: a filled gold square for a mission that
/// can start now, a hollow pale-blue square for a completed mission that can be
/// replayed, and a small dark square with a dimming veil for a locked one.
fn draw_availability_marker(
    renderer: &mut Renderer,
    transform: MenuTransform,
    x: i32,
    y: i32,
    surface_w: i32,
    surface_h: i32,
    availability: MissionAvailability,
) {
    let left = transform.origin_x + x + surface_w - 8;
    let top = transform.origin_y + y - 4;
    let outline = Renderer::create_color_16(24, 18, 8);
    match availability {
        MissionAvailability::Ready => {
            renderer.render_gpu_rect(left, top, 8, 8, [255, 226, 96, 255]);
            renderer.draw_rect_outline_screen(left - 1, top - 1, left + 9, top + 9, outline);
        }
        MissionAvailability::Completed => {
            renderer.draw_rect_outline_screen(left, top, left + 8, top + 8, outline);
            renderer.draw_rect_outline_screen(
                left + 1,
                top + 1,
                left + 7,
                top + 7,
                Renderer::create_color_16(120, 200, 255),
            );
        }
        MissionAvailability::Locked => {
            // Dim the pin so a locked mission never reads as startable.
            renderer.render_gpu_rect(
                transform.origin_x + x,
                transform.origin_y + y,
                surface_w,
                surface_h,
                [12, 10, 8, 150],
            );
            renderer.render_gpu_rect(left, top, 8, 8, [96, 88, 74, 255]);
            renderer.draw_rect_outline_screen(left - 1, top - 1, left + 9, top + 9, outline);
        }
    }
}

#[cfg(test)]
fn fixture_plays(count: u64) -> Vec<crate::campaign_progress::MissionPlay> {
    use robin_engine::campaign_history::MissionAttemptOutcome;
    let mut campaign = Campaign::default();
    campaign
        .missions
        .push(robin_engine::mission::Mission::new());
    for index in 0..count {
        campaign.record_mission_attempt(
            0,
            match index % 3 {
                0 => MissionAttemptOutcome::Won,
                1 => MissionAttemptOutcome::Lost,
                _ => MissionAttemptOutcome::Interrupted,
            },
            Some(1_783_600_000 + index as i64 * 3600),
            Some(42),
            185 + index as u32 * 35,
            Default::default(),
            &Default::default(),
            None,
        );
    }
    campaign.missions[0]
        .attempt_history()
        .attempts()
        .iter()
        .rev()
        .map(|attempt| crate::campaign_progress::MissionPlay {
            campaign_run_id: Some(42),
            attempt: attempt.clone(),
            recording: None,
        })
        .collect()
}

#[cfg(test)]
mod browser_tests {
    use super::*;
    use robin_engine::{mission::Mission, profiles::MissionProfile};

    #[test]
    fn walkable_hall_opens_from_the_manager_and_is_browse_only() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Char(b'h'))], transform, true),
            None
        );
        assert!(state.walkable_hall);
        // Enter at the entrance reaches no exhibit and never launches a mission.
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, true),
            None
        );
        assert!(!state.details_open);

        state.hall_walker.position = state.hall_layout.exhibits[1].position;
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, true),
            None
        );
        assert!(state.details_open);
        assert!(!state.walkable_hall);
        assert_eq!(state.selected_progress, 1);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, true),
            None,
            "the walkable hall never commits a mission, even from the menu"
        );
    }

    #[test]
    fn holding_a_direction_moves_the_visitor_and_escape_returns_to_the_grid() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        state.enter_hall();
        let start = state.hall_walker.position;
        assert_eq!(
            state.handle_events(vec![key(Keycode::Right)], transform, true),
            None
        );
        assert_eq!(state.hall_held, HALL_RIGHT);
        state.hall_last_tick_ms = state.hall_last_tick_ms.wrapping_sub(100);
        state.advance_hall();
        assert!(state.hall_walker.position.x > start.x);
        assert_eq!(
            state.handle_events(
                vec![GameEvent::KeyUp {
                    keycode: Keycode::Right,
                    physical_key: None,
                }],
                transform,
                true
            ),
            None
        );
        assert_eq!(state.hall_held, 0);
        let stopped = state.hall_walker.position;
        state.advance_hall();
        assert_eq!(state.hall_walker.position, stopped);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Escape)], transform, true),
            None
        );
        assert!(!state.walkable_hall);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Escape)], transform, true),
            Some(CampaignMapChoice::Quit),
            "the first Escape leaves the hall; the next leaves the manager"
        );
    }

    #[test]
    fn attack_artwork_lookup_preserves_catalogue_slots_and_missing_surfaces() {
        let mut assets = CampaignMapAssets {
            attacks: std::array::from_fn(|index| {
                Some(MenuSurface {
                    // Diagnostic handles are sufficient for lookup; this test never draws.
                    id: serde_json::from_value(serde_json::json!({"id": index + 1})).unwrap(),
                    width: 20 + index as i32,
                    height: 30 + index as i32,
                })
            }),
            ..Default::default()
        };
        assert_eq!(ATTACK_RESOURCE_IDS.len(), ATTACK_POSITIONS.len());
        for (index, &resource_id) in ATTACK_RESOURCE_IDS.iter().enumerate() {
            let expected = assets.attacks[index].unwrap();
            let surface = campaign_surface_for_resource(&assets, resource_id, 0).unwrap();
            assert_eq!(surface.id, expected.id);
            assert_eq!(
                (surface.width, surface.height),
                (expected.width, expected.height)
            );
            assets.attacks[index] = None;
            assert!(campaign_surface_for_resource(&assets, resource_id, 0).is_none());
            assets.attacks[index] = Some(expected);
        }
        assert!(campaign_surface_for_resource(&assets, i32::MIN, 0).is_none());
    }

    #[test]
    fn marker_blink_has_a_350_millisecond_half_period() {
        for cycle in [0u64, 1, 100, u64::from(u32::MAX)] {
            let start = cycle * 700_000;
            for (offset, visible) in [
                (0, true),
                (349_999, true),
                (350_000, false),
                (699_999, false),
                (700_000, true),
            ] {
                assert_eq!(marker_blink_on(start + offset), visible);
            }
        }
    }

    #[test]
    fn pseudo_debrief_delay_uses_elapsed_time_across_clock_wrap() {
        let mut state = browser();
        for now in [0, 499, 500, u32::MAX] {
            assert!(!state.pseudo_debrief_due(now));
        }
        for start in [0u32, 1, 1000, u32::MAX - 499, u32::MAX - 100, u32::MAX] {
            state.pseudo_debrief_started_at_ms = Some(start);
            for elapsed in [0u32, 1, 100, 499, 500, 501, 1000] {
                assert_eq!(
                    state.pseudo_debrief_due(start.wrapping_add(elapsed)),
                    elapsed >= 500,
                    "start={start}, elapsed={elapsed}"
                );
            }
        }
    }

    #[test]
    fn detail_lines_preserve_wrapping_blanks_and_visible_slices() {
        let mut state = browser();
        let node = &mut state.graph.nodes[0];
        node.availability_notes = vec!["First requirement".into(), "".into(), "条件".into()];
        node.briefing = Some("e\u{0301}clair 👩‍💻 mission briefing with several words. ".repeat(80));
        let font = state.assets.progress_font.as_ref().unwrap();
        let width = state.scroll_views[TEXT_VIEW].content_width() - 32;
        let mut expected = Vec::new();
        for section in detail_sections(node, &CampaignLabels::english()) {
            if section.is_empty() {
                expected.push(String::new());
            } else {
                expected.extend(
                    layout::wrap_text_for_box_font(font, section, width, usize::MAX)
                        .lines
                        .into_iter()
                        .map(|line| line.text),
                );
            }
        }
        assert!(expected.len() > DETAIL_VISIBLE_LINES);
        assert_eq!(
            detail_lines(node, font, width, &CampaignLabels::english()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            detail_lines(node, font, width, &CampaignLabels::english()).count(),
            expected.len()
        );
        for offset in [0, 1, 5, expected.len() - 1, expected.len()] {
            assert_eq!(
                detail_lines(node, font, width, &CampaignLabels::english())
                    .skip(offset)
                    .take(DETAIL_VISIBLE_LINES)
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .skip(offset)
                    .take(DETAIL_VISIBLE_LINES)
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn detail_wrapping_uses_the_supplied_viewport_width() {
        let mut state = browser();
        let node = &mut state.graph.nodes[0];
        node.briefing = Some("A long mission briefing with many words. ".repeat(40));
        let font = state.assets.progress_font.as_ref().unwrap();
        let labels = CampaignLabels::english();
        let narrow = detail_lines(node, font, 120, &labels).collect::<Vec<_>>();
        let wide = detail_lines(node, font, 480, &labels).collect::<Vec<_>>();
        assert!(narrow.len() > wide.len());
        for (width, lines) in [(120, narrow), (480, wide)] {
            for line in lines {
                assert!(font.text_width(&line) <= width, "{width}: {line}");
            }
        }
    }

    #[test]
    fn detail_sections_borrow_text_and_preserve_fallback_precedence() {
        let mut state = browser();
        let node = &mut state.graph.nodes[0];
        node.availability_notes = vec!["First requirement".into(), "".into(), "条件".into()];
        node.description = Some("Description".into());
        node.briefing = Some("Briefing 雪".into());
        let labels = CampaignLabels::english();
        let sections: Vec<_> = detail_sections(node, &labels).collect();
        assert_eq!(
            sections,
            [
                "ENTRY REQUIREMENTS",
                "First requirement",
                "",
                "条件",
                "",
                "MISSION BRIEFING",
                "Briefing 雪",
            ]
        );
        assert_eq!(sections[1].as_ptr(), node.availability_notes[0].as_ptr());
        assert_eq!(sections[3].as_ptr(), node.availability_notes[2].as_ptr());
        assert_eq!(
            sections[6].as_ptr(),
            node.briefing.as_ref().unwrap().as_ptr()
        );

        node.availability_notes.clear();
        node.briefing = Some(String::new());
        assert_eq!(
            detail_sections(node, &CampaignLabels::english()).collect::<Vec<_>>(),
            [
                "ENTRY REQUIREMENTS",
                "This mission is currently offered in Sherwood.",
                "",
                "MISSION BRIEFING",
                "",
            ]
        );
        node.briefing = None;
        assert_eq!(
            detail_sections(node, &CampaignLabels::english()).last(),
            Some("Description")
        );
        node.description = None;
        assert_eq!(
            detail_sections(node, &CampaignLabels::english()).last(),
            Some("No mission briefing is available in this content.")
        );
    }

    #[test]
    fn campaign_views_scroll_independently_and_hit_test_the_visible_cards() {
        let mut state = browser();
        let template = state.graph.nodes[0].clone();
        state.graph.nodes = (0..40)
            .map(|i| {
                let mut node = template.clone();
                node.depth = i;
                node.lane = 0;
                node
            })
            .collect();
        let t = progress_transform(1024, 768);
        state.input.virt_x = 100.0;
        state.input.virt_y = 200.0;
        state.handle_events(vec![GameEvent::MouseWheel(-2)], t, true);
        assert_eq!(state.scroll_views[TREE_VIEW].offset(), 2);
        assert_eq!(state.selected_progress, 0);
        state.presentation = CampaignPresentationMode::SherwoodMuseum;
        state.handle_events(vec![GameEvent::MouseWheel(-2)], t, true);
        assert_eq!(state.scroll_views[GALLERY_VIEW].offset(), 2);
        assert_eq!(state.scroll_views[TREE_VIEW].offset(), 2);
        state.handle_events(vec![GameEvent::MouseDown(40, 185, 1, 1)], t, true);
        assert_eq!(state.selected_progress, 8);
        state.achievement_overview = true;
        state.handle_events(vec![GameEvent::MouseWheel(-100)], t, true);
        assert!(state.scroll_views[AWARDS_VIEW].offset() > 0);
        assert_eq!(state.selected_progress, 8);
        assert_eq!(state.scroll_views[GALLERY_VIEW].offset(), 2);
    }

    #[test]
    fn submission_controls_do_not_watch_or_launch_an_unavailable_recording() {
        let mut state = browser();
        state.graph.nodes[0].plays = fixture_plays(2);
        state.details_open = true;
        let transform = progress_transform(1024, 768);
        for event in [
            key(Keycode::Char(b's')),
            GameEvent::MouseDown(800, 640, 1, 1),
        ] {
            assert_eq!(state.handle_events(vec![event], transform, true), None);
            assert!(state.details_open);
            assert_eq!(state.selected_play, 0);
            assert!(state.replay_status.contains("No recording"));
        }
    }

    #[test]
    fn mission_board_requires_a_real_mission_identity() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        for event in [
            key(Keycode::Char(b'l')),
            GameEvent::MouseDown(250, 500, 1, 1),
        ] {
            assert_eq!(state.handle_events(vec![event], transform, true), None);
            assert!(
                state
                    .replay_status
                    .contains("No leaderboard mission identity")
            );
            assert!(!state.details_open);
        }
    }

    /// The Inspect button is drawn and live only for a selectable pin.  The
    /// same click region on a locked pin must neither open the description
    /// nor emit a launch choice.
    #[test]
    fn inspect_is_inert_for_a_locked_pin() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        let mission_idx = state.graph.nodes[state.selected_progress].mission_idx;
        let inspect = || GameEvent::MouseDown(916, 732, 1, 1); // centre of (840..992, 712..752)

        state.graph.nodes[state.selected_progress].selectable = false;
        assert_eq!(state.handle_events(vec![inspect()], transform, false), None);
        assert_eq!(state.details_offset(), None);
        assert!(state.replay_status.is_empty());

        // The region itself is live: a selectable pin launches from it.  That
        // makes the locked-pin result a property of the pin state, not dead
        // click geometry.
        state.graph.nodes[state.selected_progress].selectable = true;
        assert_eq!(
            state.handle_events(vec![inspect()], transform, false),
            Some(CampaignMapChoice::SelectMission(mission_idx))
        );
    }

    /// Each detail-view leaderboard action publishes a status string, whether
    /// the board opens or the action fails.  `l` names its failure when no
    /// mission identity is linked; `f` and `s` report their own outcome.
    #[test]
    fn detail_leaderboard_actions_report_status() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        state.details_open = true;

        // Mission board: no linked identity, so the status is the explicit
        // refusal rather than a silent no-op.
        assert_eq!(
            state.handle_events(vec![key(Keycode::Char(b'l'))], transform, true),
            None
        );
        assert!(
            state
                .replay_status
                .contains("No leaderboard mission identity")
        );

        // Full-campaign board: opens or fails, but always leaves a status.
        state.replay_status.clear();
        assert_eq!(
            state.handle_events(vec![key(Keycode::Char(b'f'))], transform, true),
            None
        );
        assert!(
            !state.replay_status.is_empty(),
            "the full-campaign board action must report a status"
        );

        // Submit action: no recording is selected, so it reports why.
        state.replay_status.clear();
        assert_eq!(
            state.handle_events(vec![key(Keycode::Char(b's'))], transform, true),
            None
        );
        assert!(
            !state.replay_status.is_empty(),
            "the submit action must report a status"
        );
    }

    #[test]
    fn details_can_select_every_play_without_launching_the_mission() {
        let mut state = browser();
        state.graph.nodes[0].plays = fixture_plays(13);
        let transform = progress_transform(1024, 768);
        state.handle_events(vec![key(Keycode::Char(b'd'))], transform, true);
        for _ in 0..20 {
            state.handle_events(vec![key(Keycode::Down)], transform, true);
        }
        assert_eq!(state.selected_play, 12);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, true),
            None
        );
        assert!(state.replay_status.contains("No recording"));
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 8);
        state.input.virt_x = 580.0;
        state.input.virt_y = 300.0;
        state.handle_events(vec![GameEvent::MouseWheel(3)], transform, true);
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 5);
        assert_eq!(state.selected_play, 12);
        state.handle_events(vec![GameEvent::MouseDown(580, 265, 1, 1)], transform, true);
        assert_eq!(state.selected_play, 5);
        state.handle_events(vec![key(Keycode::Right)], transform, true);
        assert_eq!(state.selected_play, 0);
        assert_eq!(state.exhibit_grid.selected, state.selected_progress);
        assert_eq!(state.details_offset(), Some(0));
        assert!(state.replay_status.is_empty());
    }

    #[test]
    fn detail_columns_scroll_independently_and_clamp_to_content() {
        let mut state = browser();
        let font_bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../assets/core-datadir/Data/Interface/Fonts/arial.ttf"),
        )
        .expect("read checked-in Arial fixture");
        state.assets.progress_font = Some(Font::TrueType(crate::font::TrueTypeFont::from_parts(
            &[0; 32],
            15,
            0,
            0,
            &[0; 32],
            0x00FFFFFF,
            &font_bytes,
        )));
        state.graph.nodes[0].availability_notes = vec!["A requirement".into(); 50];
        state.graph.nodes[0].plays = fixture_plays(13);
        let transform = progress_transform(1024, 768);
        state.handle_events(vec![key(Keycode::Char(b'd'))], transform, true);
        state.input.virt_x = 100.0;
        state.input.virt_y = 300.0;
        state.handle_events(vec![GameEvent::MouseWheel(-1)], transform, true);
        assert_eq!(state.details_offset(), Some(3));
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 0);
        state.input.virt_x = 600.0;
        state.handle_events(vec![GameEvent::MouseWheel(-2)], transform, true);
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 2);
        assert_eq!(state.details_offset(), Some(3));
        state.handle_events(vec![GameEvent::MouseDown(580, 265, 1, 1)], transform, true);
        assert_eq!(state.selected_play, 2);
        state.handle_events(vec![GameEvent::MouseWheel(-100)], transform, true);
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 8);
        state.handle_events(vec![GameEvent::MouseWheel(100)], transform, true);
        assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 0);
        state.input.virt_x = 100.0;
        state.handle_events(vec![GameEvent::MouseWheel(-100)], transform, true);
        assert_eq!(
            state.details_offset(),
            Some(
                detail_lines(
                    &state.graph.nodes[0],
                    state.assets.progress_font.as_ref().unwrap(),
                    state.scroll_views[TEXT_VIEW].content_width() - 32,
                    &state.labels,
                )
                .count()
                    - DETAIL_VISIBLE_LINES
            )
        );
        state.handle_events(vec![GameEvent::MouseWheel(100)], transform, true);
        assert_eq!(state.details_offset(), Some(0));
        state.input.virt_y = 100.0;
        state.handle_events(vec![GameEvent::MouseWheel(-1)], transform, true);
        assert_eq!(state.details_offset(), Some(0));
    }

    #[test]
    fn double_click_opens_details_even_for_locked_missions() {
        for presentation in [
            CampaignPresentationMode::ProgressTree,
            CampaignPresentationMode::SherwoodMuseum,
        ] {
            for browsing in [false, true] {
                for selectable in [false, true] {
                    let mut state = browser();
                    state.presentation = presentation;
                    state.graph.nodes[0].selectable = selectable;
                    let (x, y, _, _) = progress_node_rect(&state.graph, presentation, 0, 0);
                    assert_eq!(
                        state.handle_events(
                            vec![GameEvent::MouseDown(x + 5, y + 5, 1, 2)],
                            progress_transform(1024, 768),
                            browsing
                        ),
                        None
                    );
                    assert_eq!(state.details_offset(), Some(0));
                    assert_eq!(state.scroll_views[HISTORY_VIEW].offset(), 0);
                }
            }
        }
    }

    #[test]
    fn mission_details_cannot_launch_a_mission_and_tabs_restore_navigation() {
        let mut state = browser();
        state.graph.nodes[0].availability_notes = vec!["A requirement".into(); 5];
        state.graph.nodes[0].selectable = true;
        let transform = progress_transform(1024, 768);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Char(b'r'))], transform, false),
            None
        );
        assert_eq!(state.details_offset(), Some(0));
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, false),
            None
        );
        state.handle_events(vec![key(Keycode::Down)], transform, false);
        assert_eq!(state.selected_play, 0);
        assert_eq!(state.details_offset(), Some(0));
        state.handle_events(vec![key(Keycode::Tab)], transform, false);
        state.handle_events(vec![key(Keycode::Char(b'd'))], transform, false);
        assert_eq!(state.details_offset(), Some(0));
        state.handle_events(vec![key(Keycode::Char(b'r'))], transform, false);
        assert_eq!(state.details_offset(), None);
        assert_eq!(state.presentation, CampaignPresentationMode::SherwoodMuseum);
    }

    #[test]
    fn permanent_award_survives_older_save_without_fabricating_current_progress() {
        use robin_engine::achievement::{
            AchievementAggregationInput, AchievementId, aggregate_achievement,
        };
        let current = aggregate_achievement(
            AchievementId::CleanHands,
            AchievementAggregationInput {
                earned_missions: 2,
                required_missions: 10,
                ..Default::default()
            },
        );
        let archived = aggregate_achievement(
            AchievementId::CleanHands,
            AchievementAggregationInput {
                envelope_complete: true,
                earned_missions: 10,
                required_missions: 10,
                ..Default::default()
            },
        );
        assert_eq!(permanent_achievement_status(current, archived), "Earned");
        assert_eq!(
            current_achievement_status(current),
            "Current campaign: 2 / 10 missions"
        );
        let unknown = aggregate_achievement(
            AchievementId::CleanHands,
            AchievementAggregationInput {
                envelope_unverifiable: true,
                ..Default::default()
            },
        );
        assert_eq!(
            permanent_achievement_status(current, unknown),
            "Unverified - incomplete records"
        );
        assert_eq!(permanent_achievement_status(unknown, archived), "Earned");
        assert_eq!(
            current_achievement_status(unknown),
            "Current campaign: incomplete records"
        );
    }

    fn browser() -> CampaignMapModalState {
        let mut profiles = engine_profiles::ProfileManager::new();
        profiles.missions.push(MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            location: MissionLocation::Sherwood,
            ..Default::default()
        });
        for id in [10, 20] {
            profiles.missions.push(MissionProfile {
                id,
                mission_name: format!("Mission {id}"),
                ..Default::default()
            });
        }
        let mut campaign = Campaign::default();
        for idx in 0..3 {
            campaign.missions.push(Mission {
                profile_idx: Some(idx),
                ..Mission::new()
            });
            campaign.accessible_mission_indices.push(idx as usize);
        }
        let graph = CampaignProgressGraph::build(&campaign, &profiles, None);
        assert_eq!(graph.nodes.len(), 2);
        assert!(graph.nodes.iter().all(|node| node.selectable));
        let history = robin_engine::campaign_history::ProfileCampaignHistory::default();
        let recording_index =
            std::sync::Arc::new(crate::mission_replays::RecordingIndex::disabled());
        CampaignMapModalState {
            items: Vec::new(),
            assets: CampaignMapAssets {
                progress_font: Some(Font::TrueType(crate::font::TrueTypeFont::from_parts(
                    &[0; 32],
                    15,
                    0,
                    0,
                    &[0; 32],
                    0x00FFFFFF,
                    include_bytes!("../../../assets/core-datadir/Data/Interface/Fonts/arial.ttf"),
                ))),
                ..CampaignMapAssets::default()
            },
            scroll_views: campaign_scroll_views(&CampaignMapAssets::default()),
            frame: FrameWnd::default(),
            exhibit_grid: ExhibitGridNavigator::new(graph.nodes.len(), 0),
            hall_layout: WorldHallLayout::new(graph.nodes.len()),
            hall_walker: WorldHallWalker::at(WorldHallLayout::new(graph.nodes.len()).entrance),
            graph,
            presentation: CampaignPresentationMode::ProgressTree,
            input: ModalInputState::new(),
            pseudo_debrief_started_at_ms: None,
            selected_classic: 0,
            selected_progress: 0,
            show_achievement_badges: true,
            achievement_overview: false,
            details_open: false,
            selected_play: 0,
            replay_status: String::new(),
            labels: CampaignLabels::english(),
            walkable_hall: false,
            hall_held: 0,
            hall_last_tick_ms: 0,
            #[cfg(not(target_arch = "wasm32"))]
            registration: None,
            #[cfg(not(target_arch = "wasm32"))]
            application: ApplicationContext::default(),
            mission_basenames: Default::default(),
            recording_index,
            lifetime_totals: history.totals(),
            lifetime_achievements: history.achievement_aggregation(),
        }
    }

    fn key(keycode: Keycode) -> GameEvent {
        GameEvent::KeyDown {
            keycode,
            physical_key: None,
        }
    }

    /// Browser builds link no recordings (`RecordingIndex::find` always returns
    /// `None`) and have no viewer, so the reachable detail-pane state is
    /// "no recording, no playback". Bind both platform facts and the control
    /// they produce; a playable build still offers Watch for a real recording.
    #[test]
    fn watch_replay_not_offered_in_browser() {
        let playback_available = crate::mission_replays::replay_playback_available();
        assert_eq!(
            playback_available,
            cfg!(not(target_arch = "wasm32")),
            "browser builds must report no local replay playback"
        );

        // The only browser-reachable state: no linked recording, no viewer.
        let (label, active) = watch_replay_control(false, playback_available);
        assert!(!active, "the Watch control must be inactive in a browser");
        assert_eq!(label, "No recording");

        // The playback-capable path is not disabled by the browser guard.
        let (label, active) = watch_replay_control(true, true);
        assert!(active);
        assert_eq!(label, "Watch replay");
    }

    #[test]
    fn browser_navigates_same_views_but_cannot_launch() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Down)], transform, true),
            None
        );
        assert_eq!(state.selected_progress, 1);
        for presentation in [
            CampaignPresentationMode::ProgressTree,
            CampaignPresentationMode::SherwoodMuseum,
        ] {
            state.presentation = presentation;
            for code in [Keycode::Return, Keycode::KpEnter, Keycode::Space] {
                assert_eq!(state.handle_events(vec![key(code)], transform, true), None);
            }
            let (x, y, _, _) =
                progress_node_rect(&state.graph, presentation, state.selected_progress, 0);
            assert_eq!(
                state.handle_events(
                    vec![GameEvent::MouseDown(x + 5, y + 5, 1, 0)],
                    transform,
                    true
                ),
                None
            );
            assert_eq!(state.selected_progress, 0);
            // The same selection still launches normally from Sherwood.
            assert_eq!(
                state.handle_events(vec![key(Keycode::Return)], transform, false),
                Some(CampaignMapChoice::SelectMission(1))
            );
        }
        assert_eq!(
            state.handle_events(vec![key(Keycode::Tab)], transform, true),
            None
        );
        assert_eq!(state.presentation, CampaignPresentationMode::ProgressTree);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Escape)], transform, true),
            Some(CampaignMapChoice::Quit)
        );
    }

    #[test]
    fn scrolled_card_iteration_preserves_order_and_hit_boundaries() {
        let mut state = browser();
        let template = state.graph.nodes[0].clone();
        state.graph.nodes = (0..40)
            .map(|index| {
                let mut node = template.clone();
                node.depth = index % 8;
                node.lane = index / 8;
                node
            })
            .collect();
        for presentation in [
            CampaignPresentationMode::ProgressTree,
            CampaignPresentationMode::SherwoodMuseum,
        ] {
            for selected in [0, 9, 24, 39] {
                for offset in [0, 1, 3, 8, 12] {
                    let expected: Vec<_> = state
                        .graph
                        .nodes
                        .iter()
                        .enumerate()
                        .filter_map(|(index, _)| {
                            let rect = progress_node_rect_scrolled(
                                &state.graph,
                                presentation,
                                selected,
                                index,
                                offset,
                            );
                            card_visible(rect).then_some((index, rect))
                        })
                        .collect();
                    let actual: Vec<_> =
                        visible_progress_cards(&state.graph, presentation, selected, offset)
                            .map(|(index, node, rect)| {
                                assert!(std::ptr::eq(node, &state.graph.nodes[index]));
                                (index, rect)
                            })
                            .collect();
                    assert_eq!(actual, expected);
                    for &(index, (x, y, w, h)) in &actual {
                        for (px, py) in [(x, y), (x + w - 1, y + h - 1)] {
                            assert_eq!(
                                progress_hit_test_scrolled(
                                    &state.graph,
                                    presentation,
                                    selected,
                                    px,
                                    py,
                                    offset
                                ),
                                Some(index)
                            );
                        }
                        for (px, py) in [(x + w, y), (x, y + h)] {
                            assert_eq!(
                                progress_hit_test_scrolled(
                                    &state.graph,
                                    presentation,
                                    selected,
                                    px,
                                    py,
                                    offset
                                ),
                                None
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn large_campaign_cards_never_overlap_and_hit_testing_matches_the_viewport() {
        let mut state = browser();
        let template = state.graph.nodes[0].clone();
        state.graph.nodes = (0..62)
            .map(|index| {
                let mut node = template.clone();
                node.mission_idx = index;
                node.depth = index % 8;
                node.lane = index / 8;
                node
            })
            .collect();
        for presentation in [
            CampaignPresentationMode::ProgressTree,
            CampaignPresentationMode::SherwoodMuseum,
        ] {
            for selected in 0..state.graph.nodes.len() {
                assert!(card_visible(progress_node_rect(
                    &state.graph,
                    presentation,
                    selected,
                    selected
                )));
                let visible: Vec<_> = (0..state.graph.nodes.len())
                    .filter_map(|index| {
                        let rect = progress_node_rect(&state.graph, presentation, selected, index);
                        card_visible(rect).then_some((index, rect))
                    })
                    .collect();
                assert!(visible.len() <= PROGRESS_PAGE_SIZE);
                if presentation == CampaignPresentationMode::ProgressTree {
                    let spine = state
                        .graph
                        .nodes
                        .iter()
                        .position(|node| {
                            node.depth == state.graph.nodes[selected].depth && node.lane == 0
                        })
                        .unwrap();
                    assert!(visible.iter().any(|(index, _)| *index == spine));
                }
                for (a, &(index, (x, y, w, h))) in visible.iter().enumerate() {
                    assert_eq!(
                        progress_hit_test(
                            &state.graph,
                            presentation,
                            selected,
                            x + w / 2,
                            y + h / 2
                        ),
                        Some(index)
                    );
                    for &(_, (bx, by, bw, bh)) in &visible[a + 1..] {
                        assert!(x + w <= bx || bx + bw <= x || y + h <= by || by + bh <= y);
                    }
                }
            }
        }
    }

    #[test]
    fn pointer_tabs_and_back_work_without_launching_or_stale_gallery_selection() {
        let mut state = browser();
        let transform = progress_transform(1024, 768);
        state.selected_progress = 1;
        let click = |x, y| {
            let (x, y) = transform.to_screen(x, y);
            vec![GameEvent::MouseDown(x, y, 1, 1)]
        };
        assert_eq!(state.handle_events(click(250, 90), transform, true), None);
        assert_eq!(state.presentation, CampaignPresentationMode::SherwoodMuseum);
        assert_eq!(state.exhibit_grid.selected, 1);
        assert_eq!(state.handle_events(click(470, 90), transform, true), None);
        assert!(state.achievement_overview);
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, false),
            None
        );
        assert_eq!(state.handle_events(click(50, 90), transform, true), None);
        assert!(!state.achievement_overview);
        let (x, y, _, _) =
            progress_node_rect(&state.graph, state.presentation, state.selected_progress, 0);
        assert_eq!(
            state.handle_events(click(x + 5, y + 5), transform, false),
            None
        );
        assert_eq!(state.selected_progress, 0);
        assert_eq!(
            state.handle_events(click(900, 90), transform, true),
            Some(CampaignMapChoice::Quit)
        );
    }

    #[test]
    fn browser_with_no_missions_still_navigates_and_closes() {
        let mut state = browser();
        state.graph.nodes.clear();
        state.exhibit_grid = ExhibitGridNavigator::new(0, 0);
        let transform = progress_transform(1024, 768);
        for code in [
            Keycode::Down,
            Keycode::Return,
            Keycode::Tab,
            Keycode::Right,
            Keycode::Return,
        ] {
            assert_eq!(state.handle_events(vec![key(code)], transform, true), None);
        }
        assert_eq!(
            state.handle_events(vec![key(Keycode::Escape)], transform, true),
            Some(CampaignMapChoice::Quit)
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn username_modal_captures_editing_and_cancel_without_navigating() {
        let mut state = browser();
        state.registration = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
            crate::leaderboard_registration::Registration::awaiting_name(),
        ))));
        let transform = progress_transform(1024, 768);
        // Reopening the screen must recover a prompt owned by an upload worker.
        let path = std::path::PathBuf::from("pending-registration.rhrec.jsonl");
        {
            let mut submissions = robin_util::sync::lock(&state.recording_index.submissions);
            submissions.seed_capture_info(
                path.clone(),
                crate::leaderboard::history::ReplaySubmissionInfo {
                    message: "Submitting replay...".into(),
                    can_submit: false,
                    url: None,
                },
            );
            let handle = submissions.registration(&path).unwrap();
            *robin_util::sync::lock(&handle) =
                robin_util::sync::lock(state.registration.as_ref().unwrap()).take();
        }
        state.registration = None;
        state.handle_events(Vec::new(), transform, true);
        assert!(state.registration_open());
        assert_eq!(
            state.handle_events(vec![key(Keycode::Return)], transform, true),
            None
        );
        assert!(
            !robin_util::sync::lock(state.registration.as_ref().unwrap())
                .as_ref()
                .unwrap()
                .busy()
        );
        state.handle_events(
            vec![
                GameEvent::TextInput {
                    text: "Robin".into(),
                },
                key(Keycode::Backspace),
            ],
            transform,
            true,
        );
        assert_eq!(
            robin_util::sync::lock(state.registration.as_ref().unwrap())
                .as_ref()
                .unwrap()
                .input
                .edit_text,
            "Robi"
        );
        assert_eq!(
            state.handle_events(vec![key(Keycode::Escape)], transform, true),
            None
        );
        assert!(state.registration.is_none());
        assert_eq!(state.selected_progress, 0);
    }
}

#[cfg(test)]
mod availability_tests {
    use super::*;
    use crate::campaign_progress::availability_notes;
    use robin_engine::campaign_history::ProfileCampaignHistory;
    use robin_engine::mission::{Mission, MissionStatus};
    use robin_engine::profiles::{MissionProfile, MissionType};
    use std::sync::Arc;

    use crate::ui_screens::MissionDescriptionButton;

    /// One campaign holding an offered, a completed and a locked mission, at
    /// three separate map locations.
    fn availability_fixture() -> (Campaign, engine_profiles::ProfileManager) {
        let mut profiles = engine_profiles::ProfileManager::new();
        profiles.missions.push(MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            location: MissionLocation::Sherwood,
            life_time: 10,
            ..Default::default()
        });
        for (id, name, location) in [
            (2, "Ready Ambush", MissionLocation::Cross1),
            (3, "Completed Castle", MissionLocation::Derby),
            (4, "Locked Castle", MissionLocation::York),
        ] {
            profiles.missions.push(MissionProfile {
                id,
                mission_name: name.into(),
                location,
                mission_type: MissionType::Historical,
                max_ransom: 200_000,
                life_time: 10,
                ..Default::default()
            });
        }
        let mut campaign = Campaign::default();
        for profile_idx in 0..4 {
            campaign.missions.push(Mission {
                profile_idx: Some(profile_idx),
                ..Mission::new()
            });
        }
        campaign.accessible_mission_indices.push(1);
        campaign.missions[2].status = MissionStatus::Won;
        (campaign, profiles)
    }

    fn items(
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
    ) -> Vec<CampaignMapItem> {
        campaign_map_items(campaign, profiles, None, |profile| {
            (profile.mission_name.clone(), String::new())
        })
    }

    fn classic_state(
        items: Vec<CampaignMapItem>,
        campaign: &Campaign,
        profiles: &engine_profiles::ProfileManager,
    ) -> CampaignMapModalState {
        let graph = CampaignProgressGraph::build(campaign, profiles, None);
        let history = ProfileCampaignHistory::default();
        let assets = CampaignMapAssets::default();
        let frame = build_campaign_frame(&items, &CampaignMapState::default(), &assets);
        CampaignMapModalState {
            items,
            scroll_views: campaign_scroll_views(&assets),
            frame,
            exhibit_grid: ExhibitGridNavigator::new(graph.nodes.len(), 0),
            hall_layout: WorldHallLayout::new(graph.nodes.len()),
            hall_walker: WorldHallWalker::at(WorldHallLayout::new(graph.nodes.len()).entrance),
            graph,
            presentation: CampaignPresentationMode::ClassicMap,
            input: ModalInputState::new(),
            pseudo_debrief_started_at_ms: None,
            selected_classic: 0,
            selected_progress: 0,
            show_achievement_badges: false,
            achievement_overview: false,
            details_open: false,
            selected_play: 0,
            replay_status: String::new(),
            labels: CampaignLabels::english(),
            walkable_hall: false,
            hall_held: 0,
            hall_last_tick_ms: 0,
            #[cfg(not(target_arch = "wasm32"))]
            registration: None,
            #[cfg(not(target_arch = "wasm32"))]
            application: ApplicationContext::default(),
            mission_basenames: profiles
                .missions
                .iter()
                .map(|profile| (profile.id, profile.mission_filename.clone()))
                .collect(),
            recording_index: Arc::new(crate::mission_replays::RecordingIndex::disabled()),
            lifetime_totals: history.totals(),
            lifetime_achievements: history.achievement_aggregation(),
            assets,
        }
    }

    #[test]
    fn campaign_map_items_carry_ready_completed_and_locked_states() {
        let (campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        assert_eq!(items.len(), 3, "one pin per occupied map location");
        let state_at = |location| {
            items
                .iter()
                .find(|item| item.location == location)
                .map(|item| item.availability)
        };
        assert_eq!(
            state_at(MissionLocation::Cross1),
            Some(MissionAvailability::Ready)
        );
        assert_eq!(
            state_at(MissionLocation::Derby),
            Some(MissionAvailability::Completed)
        );
        assert_eq!(
            state_at(MissionLocation::York),
            Some(MissionAvailability::Locked)
        );

        let locked = items
            .iter()
            .find(|item| item.location == MissionLocation::York)
            .expect("locked pin");
        let mut text_resources = ResourceManager::new();
        let screen = MissionDescriptionScreen::create(
            locked.mission_idx,
            &campaign.missions[locked.mission_idx],
            &campaign,
            &profiles,
            None,
            &mut text_resources,
        );
        assert!(
            !screen.show_start_mission,
            "a locked mission must not offer the start action"
        );
        assert!(!screen.is_enabled(MissionDescriptionButton::StartMission));
        assert!(
            !screen
                .buttons()
                .contains(&MissionDescriptionButton::StartMission),
            "the locked dialog must not build a start button"
        );
        let reasons = availability_notes(&campaign, &profiles, locked.mission_idx).join(" ");
        assert!(
            !reasons.is_empty(),
            "a locked mission must have a reason to show"
        );
        assert!(
            screen.description.ends_with(&reasons),
            "the locked dialog must explain why: {}",
            screen.description
        );

        let ready = items
            .iter()
            .find(|item| item.location == MissionLocation::Cross1)
            .expect("ready pin");
        assert!(
            MissionDescriptionScreen::create(
                ready.mission_idx,
                &campaign.missions[ready.mission_idx],
                &campaign,
                &profiles,
                None,
                &mut text_resources,
            )
            .show_start_mission
        );
    }

    #[test]
    fn locked_pin_cannot_dispatch_a_commit() {
        let (campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        let locked = items
            .iter()
            .position(|item| item.availability == MissionAvailability::Locked)
            .expect("locked pin");
        let ready = items
            .iter()
            .position(|item| item.availability == MissionAvailability::Ready)
            .expect("ready pin");
        let mut state = classic_state(items.clone(), &campaign, &profiles);
        let transform = MenuTransform::centered(640, 480);

        // Every classic-map start path refuses the locked pin.
        state.selected_classic = locked;
        for code in [Keycode::Return, Keycode::KpEnter, Keycode::Space] {
            assert_eq!(
                state.handle_events(
                    vec![GameEvent::KeyDown {
                        keycode: code,
                        physical_key: None
                    }],
                    transform,
                    false
                ),
                None,
                "key {code:?} must not dispatch a commit for a locked mission"
            );
        }
        let (x, y) = LOCATION_POSITIONS[items[locked].loc_idx];
        let (sx, sy) = transform.to_screen(x as i32 + 2, y as i32 + 2);
        assert_eq!(
            state.handle_events(
                vec![
                    GameEvent::MouseDown(sx, sy, 1, 1),
                    GameEvent::MouseUp(sx, sy, 1),
                ],
                transform,
                false
            ),
            None,
            "clicking a locked pin must not dispatch a commit"
        );

        // The ready pin still commits, so the gate is the state, not the map.
        state.selected_classic = ready;
        assert_eq!(
            state.handle_events(
                vec![GameEvent::KeyDown {
                    keycode: Keycode::Return,
                    physical_key: None
                }],
                transform,
                false
            ),
            Some(CampaignMapChoice::SelectMission(items[ready].mission_idx))
        );

        // `Campaign::select_next_mission` asserts on exactly this pair
        // ("neither accessible nor completed"), so a dispatched commit would
        // panic in the engine; the checks above are what keep it unreached.
        let mission_idx = items[locked].mission_idx;
        assert!(!campaign.is_mission_accessible(mission_idx));
        assert!(!campaign.is_mission_replayable(mission_idx));
    }

    #[test]
    fn a_locked_pin_has_no_hover_highlight_selection_or_click_claim() {
        let (campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        let locked = items
            .iter()
            .position(|item| item.availability == MissionAvailability::Locked)
            .expect("locked pin");
        let mut state = classic_state(items.clone(), &campaign, &profiles);
        let transform = MenuTransform::centered(640, 480);
        let initial = state.selected_classic;
        assert_ne!(initial, locked, "the map opens on a ready pin");

        // A locked pin is not an interactive widget: nothing to highlight,
        // nothing to press, and no hover state that could open a tooltip.
        assert!(
            !state
                .frame
                .widget(items[locked].loc_idx as u32)
                .expect("locked pin widget")
                .base()
                .enabled,
            "a locked pin must not be an interactive widget"
        );

        let (x, y) = LOCATION_POSITIONS[items[locked].loc_idx];
        let (sx, sy) = transform.to_screen(x as i32 + 2, y as i32 + 2);
        assert_eq!(
            state.handle_events(
                vec![GameEvent::MouseMove {
                    x: sx,
                    y: sy,
                    xrel: 0,
                    yrel: 0
                }],
                transform,
                false
            ),
            None
        );
        assert_eq!(
            state.selected_classic, initial,
            "hovering a locked pin must not select it or surface its tooltip"
        );
        assert_eq!(
            state
                .frame
                .widget(items[locked].loc_idx as u32)
                .expect("locked pin widget")
                .base()
                .state,
            UiState::Default,
            "a locked pin must not show a hover highlight"
        );
    }

    /// Screen corners and edge midpoints, where a pointer-driven child window
    /// has to be slid back into view.
    fn screen_anchors(width: i32, height: i32) -> [(i32, i32); 9] {
        [
            (0, 0),
            (width / 2, 0),
            (width, 0),
            (0, height / 2),
            (width / 2, height / 2),
            (width, height / 2),
            (0, height),
            (width / 2, height),
            (width, height),
        ]
    }

    #[test]
    fn short_description_window_stays_on_screen_at_every_edge_and_viewport() {
        for (width, height) in [(2259, 1271), (800, 600)] {
            let transform = MenuTransform::centered(width, height);
            for anchor in screen_anchors(width, height) {
                let pointer = transform.from_screen(anchor.0, anchor.1);
                for window_height in [100, 344] {
                    let (x, y) = ShortMissionDescriptionWindow::origin(
                        transform,
                        (width, height),
                        pointer,
                        window_height,
                    );
                    let (sx, sy) = transform.to_screen(x, y);
                    assert!(
                        sx >= 0 && sy >= 0,
                        "{width}x{height} anchor {anchor:?}: window at ({sx}, {sy}) starts off screen"
                    );
                    assert!(
                        sx + ShortMissionDescriptionWindow::WIDTH <= width,
                        "{width}x{height} anchor {anchor:?}: window crosses the right edge"
                    );
                    assert!(
                        sy + window_height <= height,
                        "{width}x{height} anchor {anchor:?}: window crosses the bottom edge"
                    );
                }
            }
        }

        // The window is not held inside the map panel: on a wide window a
        // pointer near the right screen edge puts it past the panel's edge.
        let transform = MenuTransform::centered(2259, 1271);
        let pointer = transform.from_screen(2258, 600);
        let (x, _) = ShortMissionDescriptionWindow::origin(transform, (2259, 1271), pointer, 100);
        assert!(transform.to_screen(x, 0).0 > transform.origin_x + MAP_W);
    }

    #[test]
    fn classic_pointer_ignores_positions_outside_the_map_panel() {
        let (campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        let mut state = classic_state(items, &campaign, &profiles);

        for (x, y) in [
            (0, 0),
            (MAP_W - 1, 0),
            (0, MAP_H - 1),
            (MAP_W - 1, MAP_H - 1),
        ] {
            state.input.virt_x = x as f32;
            state.input.virt_y = y as f32;
            assert_eq!(
                state.classic_pointer(),
                Some((x, y)),
                "the panel edge ({x}, {y}) is inside the map"
            );
        }
        for (x, y) in [
            (-1, 0),
            (0, -1),
            (MAP_W, 0),
            (0, MAP_H),
            (MAP_W, MAP_H),
            (-400, -400),
        ] {
            state.input.virt_x = x as f32;
            state.input.virt_y = y as f32;
            assert_eq!(
                state.classic_pointer(),
                None,
                "({x}, {y}) is outside the map panel and must not be clamped onto it"
            );
        }
    }

    #[test]
    fn click_outside_the_map_panel_hits_no_pin_and_keeps_the_pointer() {
        let (campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        let ready = items
            .iter()
            .position(|item| item.availability.starts_mission())
            .expect("ready pin");
        let mut state = classic_state(items.clone(), &campaign, &profiles);
        let transform = MenuTransform::centered(2259, 1271);
        // Start on a pin the hover must move away from.
        state.selected_classic = (ready + 1) % items.len();

        let (px, py) = LOCATION_POSITIONS[items[ready].loc_idx];
        let inside = transform.to_screen(px as i32 + 2, py as i32 + 2);
        assert_eq!(
            state.handle_events(
                vec![GameEvent::MouseMove {
                    x: inside.0,
                    y: inside.1,
                    xrel: 0,
                    yrel: 0,
                }],
                transform,
                false
            ),
            None
        );
        assert_eq!(state.selected_classic, ready, "hovering the pin selects it");

        // A click in the empty screen around the panel is not swallowed: it
        // reaches the map, keeps the real pointer position (so the cursor keeps
        // moving) and activates nothing.
        let outside = (2259 - 4, 1271 - 4);
        assert_eq!(
            state.handle_events(
                vec![
                    GameEvent::MouseDown(outside.0, outside.1, 1, 1),
                    GameEvent::MouseUp(outside.0, outside.1, 1),
                ],
                transform,
                false
            ),
            None
        );
        assert_eq!(
            transform.from_screen(outside.0, outside.1),
            (state.input.virt_x as i32, state.input.virt_y as i32),
            "the pointer position outside the panel is kept, not clamped or dropped"
        );
        assert_eq!(state.input.cursor_screen_position(), Some(outside));
        assert_eq!(state.selected_classic, ready);

        // Back inside, the same click still starts the ready mission. A menu
        // button needs one hovered frame before it accepts the press.
        assert_eq!(
            state.handle_events(
                vec![
                    GameEvent::MouseMove {
                        x: inside.0,
                        y: inside.1,
                        xrel: 0,
                        yrel: 0,
                    },
                    GameEvent::MouseDown(inside.0, inside.1, 1, 1),
                    GameEvent::MouseUp(inside.0, inside.1, 1),
                ],
                transform,
                false
            ),
            Some(CampaignMapChoice::SelectMission(items[ready].mission_idx))
        );
    }

    /// The completed pin is the map's replay entry. Selecting it runs the
    /// engine's practice-replay path, whose terminal update restores the exact
    /// pre-selection rewards instead of banking the practice run's earnings.
    #[test]
    fn completed_mission_replay_leaves_rewards_unchanged() {
        use robin_engine::campaign::CampaignValue;
        use robin_engine::campaign_history::MissionAttemptOutcome;
        let (mut campaign, profiles) = availability_fixture();
        let items = items(&campaign, &profiles);
        let replay = items
            .iter()
            .find(|item| item.availability == MissionAvailability::Completed)
            .expect("completed pin");
        let idx = replay.mission_idx;
        assert!(campaign.is_mission_replayable(idx));

        campaign.set_value(CampaignValue::Ransom, 321);
        campaign.set_value(CampaignValue::Score, 17);
        let rewards = bitcode::encode(&campaign.values);

        // This is the selection the map dispatches for a completed pin: the
        // engine captures its return snapshot before the practice run starts.
        campaign.select_next_mission(Some(idx), &profiles).unwrap();
        assert_eq!(campaign.history_replay_mission(), Some(idx));
        campaign.current_mission_idx = Some(idx);

        // Rewards earned inside the practice run must not reach the campaign.
        campaign.set_value(CampaignValue::Ransom, 0);
        campaign.set_value(CampaignValue::Score, 9_999);
        campaign.record_mission_attempt(
            idx,
            MissionAttemptOutcome::Won,
            Some(123_456),
            Some(987_654),
            80,
            Default::default(),
            &Default::default(),
            None,
        );

        assert_eq!(bitcode::encode(&campaign.values), rewards);
        assert_eq!(campaign.history_replay_mission(), None);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod capture_tests {
    use super::*;
    use std::sync::Arc;

    /// Real campaign names and fonts, rendered through the production screen.
    /// Explicitly opt in because this requires game data and a GPU/software adapter.
    #[test]
    #[ignore = "requires game data and an offscreen wgpu adapter; see docs/CAMPAIGN_HISTORY.md"]
    fn capture_campaign_ui() {
        // The workspace root is the install root holding assets/core-datadir.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let data = robin_test_support::original_data::data_directory("");
        // Relative capture directories resolve against the workspace root.
        let output = root.join(
            std::env::var_os("ROBIN_UI_CAPTURE_DIR").unwrap_or_else(|| "target/campaign-ui".into()),
        );
        let output = output.as_path();
        std::fs::create_dir_all(output).unwrap();
        let (campaign, profiles, context) =
            crate::main_entry::rust_init_with_roots(Some(&data), Some(root))
                .expect("initialize capture content");
        let gpu = offscreen_gpu();
        for (width, height) in [(1024, 768)] {
            let mut renderer = Renderer::offscreen(gpu.clone(), width, height);
            let mut resources = IngameMenuResources::new(
                &mut renderer,
                context.shipping().unwrap(),
                context.preparation_files().unwrap().clone(),
            )
            .expect("campaign menu assets");
            let mut state = CampaignMapModalState::new_browser(
                &context,
                &mut renderer,
                &campaign,
                &profiles,
                &mut resources,
            );
            assert!(
                !state.graph.nodes.is_empty(),
                "capture content must contain campaign missions"
            );
            write_capture_json(output, "mission-profiles.json", &profiles.missions);
            seed_capture_history(&mut state);
            // Explicit visual fixtures: no upload, identity signing, or local store writes.
            for node in &mut state.graph.nodes {
                for (index, play) in node.plays.iter_mut().enumerate() {
                    let path =
                        std::path::PathBuf::from(format!("capture/{}/{}", node.mission_id, index));
                    let submitted = index % 2 == 1;
                    robin_util::sync::lock(&state.recording_index.submissions).seed_capture_info(
                        path.clone(),
                        crate::leaderboard::history::ReplaySubmissionInfo {
                            message: if submitted {
                                "Submitted / open verification status online"
                            } else {
                                "Not submitted"
                            }
                            .into(),
                            can_submit: !submitted,
                            url: submitted.then(|| {
                                "https://example.test/leaderboards/?submission=capture".into()
                            }),
                        },
                    );
                    play.recording = Some(path);
                }
            }
            write_capture_json(output, "campaign-graph.json", &state.graph);
            capture_progress_views(&mut renderer, &mut state, output, width, height);
            let mut mission_renderer = Renderer::offscreen(gpu.clone(), 640, 480);
            mission_renderer.begin_gpu_frame_clear();
            mission_renderer.begin_ui_only_frame();
            let mut registration = crate::leaderboard_registration::Registration::awaiting_name();
            for ch in "Robin".chars() {
                registration.input.insert_character(ch);
            }
            registration.draw(
                &mut mission_renderer,
                resources.label_font_any().unwrap(),
                MenuTransform::centered(640, 480),
                (48, 88),
            );
            write_capture_png(
                &mut mission_renderer,
                &output.join("registration-mission-end-640x480.png"),
            );
        }
    }

    fn write_capture_json(output: &std::path::Path, name: &str, value: &impl serde::Serialize) {
        serde_json::to_writer_pretty(std::fs::File::create(output.join(name)).unwrap(), value)
            .unwrap_or_else(|error| panic!("capture {name}: {error}"));
    }

    fn offscreen_gpu() -> crate::window::GpuContext {
        pollster::block_on(async {
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::VULKAN);
            let instance = Arc::new(wgpu::Instance::new(descriptor));
            let options = wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            };
            let adapter = instance
                .request_adapter(&options)
                .await
                .expect("offscreen adapter");
            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("campaign UI capture"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                        .using_resolution(adapter.limits()),
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                    trace: wgpu::Trace::Off,
                })
                .await
                .expect("offscreen device");
            crate::window::GpuContext {
                instance,
                adapter: Arc::new(adapter),
                device: Arc::new(device),
                queue: Arc::new(queue),
                surface_format: wgpu::TextureFormat::Rgba8UnormSrgb,
            }
        })
    }

    /// Keep real current-campaign availability, with synthetic archived
    /// records to exercise loading an older save without losing badges.
    fn seed_capture_history(state: &mut CampaignMapModalState) {
        for (idx, node) in state.graph.nodes.iter_mut().enumerate() {
            node.lifetime_attempt_count = node.attempt_count;
            node.lifetime_win_count = node.win_count;
            // Older-save fixture: this mission has records but is not yet available here.
            if idx % 5 == 4 && node.kind.is_field_mission() {
                node.plays = fixture_plays(13);
                node.lifetime_attempt_count = node.plays.len();
                node.lifetime_win_count = 2;
                node.best.fastest_win_seconds = Some(185);
                node.badges
                    .insert(robin_engine::achievement::AchievementId::CleanHands);
                node.badge_count = node.badges.len();
            }
        }
        use robin_engine::achievement::{
            AchievementAggregationInput, AchievementAggregationSummary, AchievementId,
        };
        state.graph.campaign_achievements =
            AchievementAggregationSummary::from_inputs(|id| AchievementAggregationInput {
                earned_missions: u32::from(id == AchievementId::CleanHands) * 2,
                required_missions: 10,
                envelope_unverifiable: id == AchievementId::Ruthless,
                unverifiable_missions: u32::from(id == AchievementId::Ruthless),
                ..Default::default()
            });
        state.graph.lifetime_achievements =
            AchievementAggregationSummary::from_inputs(|id| AchievementAggregationInput {
                envelope_complete: true,
                earned_missions: if matches!(
                    id,
                    AchievementId::CleanHands | AchievementId::PileOBones
                ) {
                    10
                } else {
                    0
                },
                required_missions: 10,
                unverifiable_missions: u32::from(id == AchievementId::Ruthless),
                ..Default::default()
            });
        state.lifetime_totals.attempts = state
            .graph
            .nodes
            .iter()
            .map(|node| node.lifetime_attempt_count as u64)
            .sum();
        state.lifetime_totals.wins = state
            .graph
            .nodes
            .iter()
            .map(|node| node.lifetime_win_count as u64)
            .sum();
        state.graph.completed_missions = state
            .graph
            .nodes
            .iter()
            .filter(|node| {
                node.kind.is_field_mission() && node.state == MissionProgressState::Completed
            })
            .count();
    }

    /// Longest detail text, first, fifth, middle, last and deepest-lane nodes.
    fn capture_selections(state: &CampaignMapModalState) -> [usize; 6] {
        [
            state
                .graph
                .nodes
                .iter()
                .enumerate()
                .max_by_key(|(_, node)| {
                    detail_lines(
                        node,
                        state.assets.progress_font.as_ref().unwrap(),
                        state.scroll_views[TEXT_VIEW].content_width() - 32,
                        &state.labels,
                    )
                    .count()
                })
                .unwrap()
                .0,
            0,
            4.min(state.graph.nodes.len() - 1),
            state.graph.nodes.len() / 2,
            state.graph.nodes.len() - 1,
            state
                .graph
                .nodes
                .iter()
                .enumerate()
                .max_by_key(|(_, node)| node.lane)
                .unwrap()
                .0,
        ]
    }

    fn capture_progress_views(
        renderer: &mut Renderer,
        state: &mut CampaignMapModalState,
        output: &std::path::Path,
        width: u16,
        height: u16,
    ) {
        for (name, mode) in [
            ("tree", CampaignPresentationMode::ProgressTree),
            ("gallery", CampaignPresentationMode::SherwoodMuseum),
            ("achievements", CampaignPresentationMode::ProgressTree),
            ("details", CampaignPresentationMode::ProgressTree),
            ("details-more", CampaignPresentationMode::ProgressTree),
            ("details-submitted", CampaignPresentationMode::ProgressTree),
            ("registration", CampaignPresentationMode::ProgressTree),
        ] {
            state.registration = (name == "registration").then(|| {
                let mut registration =
                    crate::leaderboard_registration::Registration::awaiting_name();
                for ch in "Robin".chars() {
                    registration.input.insert_character(ch);
                }
                std::sync::Arc::new(std::sync::Mutex::new(Some(registration)))
            });
            for selected in capture_selections(state) {
                renderer.begin_gpu_frame_clear();
                renderer.begin_ui_only_frame();
                render_campaign_progress(
                    renderer,
                    progress_transform(width as i32, height as i32),
                    &state.graph,
                    &state.assets,
                    ProgressViewState {
                        selected,
                        presentation: mode,
                        show_achievement_badges: true,
                        lifetime_totals: state.lifetime_totals,
                        browsing: true,
                        achievement_overview: name == "achievements",
                        details_scroll: name
                            .starts_with("details")
                            .then_some(usize::from(name == "details-more")),
                        history_scroll: if name == "details-more" { 8 } else { 0 },
                        selected_play: if name == "details-more" {
                            10
                        } else if name == "details-submitted" {
                            1
                        } else {
                            0
                        },
                    },
                    &state.labels,
                    "",
                    None,
                    Some(&state.recording_index),
                );
                state.draw_registration(renderer, progress_transform(width as i32, height as i32));
                let path = output.join(format!("{name}-{width}x{height}-{selected}.png"));
                write_capture_png(renderer, &path);
            }
        }
    }

    fn write_capture_png(renderer: &mut Renderer, path: &std::path::Path) {
        let (w, h, pixels) = renderer.try_capture_frame_rgba().expect("read UI pixels");
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = png::Encoder::new(file, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        eprintln!("Captured {}", path.display());
    }
}
