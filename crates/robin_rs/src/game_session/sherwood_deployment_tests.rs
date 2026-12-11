//! The speed a script records reaches the actor as its movement order.
//!
//! `sherwood.scb` records two movement orders for a returning PC:
//!
//! * `StartUp.SendToDeploymentZone` (class-relative address 51) answers the
//!   rail's start-up message 1000 with `ICONST tmp4 = 1` at byte offset 118 and
//!   `RecordMove(pc, point, tmp4)` at 119 — the run into the deployment zone.
//! * `Zone_de_deployement_8000002d.SendAway` (address 0), reached from the
//!   deployment zone's `EnterZone` while the mission team already fills the
//!   next mission's beam-me quota, records the same move with
//!   `ICONST tmp0 = 0` at byte offset 19 and `RecordMove(...)` at 20 — the walk
//!   back out.
//!
//! Replaying the rail's message against the retail mission pins both
//! directions at the actor instead of only inside the native: a recorded
//! style of 1 must install `RunningUpright` and a recorded style of 0 must
//! install `WalkingUpright`.
#![cfg(test)]

use std::sync::Arc;

use robin_engine::element::{ActionState, EntityId};
use robin_engine::engine::{
    Engine, EngineArgs, LevelAssets, LevelLoadArgs, SimConfig, SimulationFrameInput,
};
use robin_engine::order::OrderType;
use robin_engine::player_command::{PlayerCommand, PlayerInput};

/// Start-up message the Sherwood `GoToExit` control sends the script.
const GO_TO_EXIT_STARTUP_MESSAGE: i32 = 1000;
/// Frames the PC idles before the press; the run must not start earlier.
const IDLE_FRAMES: usize = 40;
/// Frames observed after the press: the run, the zone's answer, and the stop.
const OBSERVED_FRAMES: usize = 400;

/// One frame of the observed PC's movement state.
#[derive(Clone, Copy, Debug)]
struct FrameState {
    order: Option<OrderType>,
    action_state: ActionState,
}

fn sherwood_engine() -> (Engine, LevelAssets) {
    sherwood_engine_opts(&[], true, &[0, 1, 2, 3, 4])
}

fn sherwood_engine_opts(
    extra_accessible: &[usize],
    prefill_team: bool,
    gang: &[usize],
) -> (Engine, LevelAssets) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let data = robin_test_support::original_data::data_directory("");
    let (_campaign, profiles, context) =
        crate::main_entry::rust_init_with_roots(Some(&data), Some(root)).unwrap();
    let files = context.preparation_files().unwrap().clone();
    let mut bank_host = crate::Host::scratch(640.0, 480.0);
    bank_host
        .frontend
        .resources
        .frame_holder_before_publication_mut()
        .initialize_sprite_bank_with_files(".", &files)
        .unwrap();

    let mission = profiles
        .missions
        .iter()
        .position(|profile| profile.mission_filename.eq_ignore_ascii_case("Sherwood"))
        .expect("the retail profile catalog must name the Sherwood mission");
    let mut campaign = robin_engine::campaign::Campaign::from_profiles(
        &profiles,
        robin_engine::player_profile::DifficultyLevel::Medium,
    );
    campaign.current_mission_idx = Some(mission);
    campaign
        .accessible_mission_indices
        .extend(extra_accessible.iter().copied());
    // `GetNumberOfBeamMes` answers the retail default of 5 while no next
    // mission is chosen, so a five-man team already fills the quota: the
    // deployment zone walks the arriving PC back out instead of recruiting it.
    let team: Vec<usize> = gang.to_vec();
    campaign.gang_indices = team.clone();
    if prefill_team {
        campaign.mission_team_indices = team;
    }

    let mut assets = LevelAssets::new();
    assets.profile_manager = profiles.clone();
    assets.sprite_scriptor = Arc::new(robin_engine::sprite_script::SpriteScriptor::with_resources(
        Arc::new(robin_engine::sprite_script::MissionResourceEnvironment::from_files(&files)),
    ));
    assets.bank_signature = bank_host.frontend.resources.frame_holder().signature();
    let path = files.resolve_data_path("Data/Levels/Sherwood.scb").unwrap();
    let program = robin_engine::script_manager::ScriptProgram::from_scb(
        robin_assets::scb::parse_file(&path).unwrap(),
    )
    .unwrap();
    assets.scripts.mission_programs = Arc::new(std::collections::BTreeMap::from([(
        "Sherwood".to_owned(),
        Arc::new(program),
    )]));
    let mut text = robin_assets::resource_manager::ResourceManager::with_files(files.clone());
    text.attach_resource_file("Data/Text/Level.res").unwrap();
    (assets.peasant_firstnames, assets.peasant_surnames) =
        crate::game_session::load_peasant_name_pool(&mut text).unwrap();
    assets.fixed_vip_names = crate::game_session::load_fixed_vip_name_map(&mut text).unwrap();
    let loaded = robin_engine::engine::level_loading::load_mission_for_campaign_with_files(
        &campaign,
        &profiles,
        "Data/Levels",
        &mut |_| {},
        &files,
    )
    .unwrap();
    let engine = Engine::new(EngineArgs {
        campaign,
        level: LevelLoadArgs {
            assets: &mut assets,
            level_directory: "Data/Levels",
            progress: &mut |_| {},
            loaded,
            bg_pixel_dims: (4096.0, 4096.0),
        },
        ground_mark_sprite: None,
        titbit_row_frame_counts: Vec::new(),
        rng_seed: 0x5eed,
        original_rng_replay: None,
        sim_config: SimConfig {
            script_enabled: true,
            ..SimConfig::default()
        },
    })
    .unwrap();
    (engine, assets)
}

/// Select the PC the rail's message will move and report its movement state
/// for every frame before and after the press.
fn press_go_to_exit() -> (EntityId, Vec<FrameState>, Vec<FrameState>) {
    let (mut engine, assets) = sherwood_engine();
    let pc: EntityId = engine
        .pc_ids()
        .first()
        .copied()
        .expect("Sherwood must construct its PCs");
    engine
        .advance_frame_without_hash(
            &assets,
            SimulationFrameInput::from_player_inputs(vec![PlayerInput::host(
                PlayerCommand::SelectPc {
                    pc_id: pc,
                    append: false,
                },
            )])
            .with_post_initialize(true),
        )
        .unwrap();

    let observe = |engine: &Engine| FrameState {
        order: engine.actor_order_type(pc),
        action_state: engine
            .get_entity(pc)
            .and_then(|entity| entity.actor_data())
            .expect("the selected PC keeps actor data")
            .action_state,
    };
    let mut before = Vec::with_capacity(IDLE_FRAMES);
    for _ in 0..IDLE_FRAMES {
        before.push(observe(&engine));
        engine
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
    }

    engine
        .advance_frame_without_hash(
            &assets,
            SimulationFrameInput::from_player_inputs(vec![PlayerInput::host(
                PlayerCommand::DispatchStartupMessage {
                    msg: GO_TO_EXIT_STARTUP_MESSAGE,
                    arg1: 0,
                    arg2: 0,
                },
            )]),
        )
        .unwrap();
    let mut after = Vec::with_capacity(OBSERVED_FRAMES);
    for _ in 0..OBSERVED_FRAMES {
        after.push(observe(&engine));
        engine
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
    }
    (pc, before, after)
}

fn assert_never_moves(frames: &[FrameState], pc: EntityId, what: &str) {
    let moved: Vec<_> = frames
        .iter()
        .filter(|frame| {
            matches!(
                frame.order,
                Some(OrderType::WalkingUpright | OrderType::RunningUpright)
            )
        })
        .collect();
    assert!(
        moved.is_empty(),
        "{pc:?} must stand still {what}, observed {moved:?}"
    );
}

/// The Pseudo conversion sequence the driver now mirrors from the HUD:
/// commit the Pseudo, turn blazon mode on, let the scripted scenes settle,
/// *then* select the convertible peasant and send the rail message. The
/// settling matters — measured in-engine (H39 @ ab4c81516): ~25 frames
/// after the commit/blazon posts, Sherwood's own scenes clear the seat
/// selection (post-map LockUser scene; Robin-speech `Select(0)`), so a
/// selection made before those posts is gone when msg-1000 reads it and
/// the zone admits nobody. Selecting after the settle admits him
/// (`EnterZone` -> `AddPCToMissionTeam`, gated on
/// `GetNextPlayedMission() != 0`).
///
/// The walk itself still races the Robin-speech gather: the speech
/// records `Timer(50..249)` + `RecordMove(gather)` + `Turn` per PC, and
/// when the Timer expires (~frame 181 measured) the gather Move
/// (Normal) interrupts the deployment run (Normal) before zone entry —
/// the peasant stops at the gather point. A retail player re-presses
/// GoToExit; this test does the same, bounded, and asserts admission.
#[test]
#[ignore = "requires full game data via ROBINHOOD_DATA_DIR"]
fn pseudo_blazon_walk_admits_peasant_selected_after_settle() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let data = robin_test_support::original_data::data_directory("");
    let (_c, catalog, _ctx) =
        crate::main_entry::rust_init_with_roots(Some(&data), Some(root)).unwrap();
    let scout = robin_engine::campaign::Campaign::from_profiles(
        &catalog,
        robin_engine::player_profile::DifficultyLevel::Medium,
    );
    let pseudo_campaign_idx = if scout.mission_is_pseudo(2, &catalog) {
        2
    } else {
        (0..scout.missions.len())
            .find(|&idx| scout.mission_is_pseudo(idx, &catalog))
            .expect("retail campaign must contain a Pseudo mission")
    };
    // Prefilled construction, as in the rail tests and live Sherwood
    // entry: with an empty starting team the spawn plan instances only a
    // single non-playable peasant entity, which no selection can ever
    // admit — a construction artifact, not the conversion path.
    let (mut engine, assets) =
        sherwood_engine_opts(&[pseudo_campaign_idx], true, &[0, 5, 6, 7, 8, 9]);
    let step = |engine: &mut Engine, inputs: Vec<PlayerInput>| {
        engine
            .advance_frame_without_hash(&assets, SimulationFrameInput::from_player_inputs(inputs))
            .unwrap();
    };
    engine
        .advance_frame_without_hash(
            &assets,
            SimulationFrameInput::default().with_post_initialize(true),
        )
        .unwrap();
    // PCs become playable/active only once the opening script beat has run,
    // so choose the conversion peasant after post-initialization rather
    // than against the freshly constructed engine.
    //
    // The conversion team is the gang's playable non-VIP peasants.
    // (Robin, `pc_ids().first()`, is a VIP and therefore unselectable
    // while blazon mode is on; some gang entities are not instanced as
    // playable PCs at all. Selecting either would test a reject, not
    // the admission.)
    let pc: EntityId = engine
        .pc_ids()
        .iter()
        .copied()
        .find(|&id| {
            engine
                .get_entity(id)
                .and_then(|e| e.pc_data())
                .is_some_and(|pc| {
                    pc.playable
                        && assets
                            .profile_manager
                            .get_character(pc.profile_index)
                            .is_some_and(|character| !character.vip)
                })
        })
        .expect("Sherwood must construct a playable non-VIP convertible peasant");
    step(
        &mut engine,
        vec![PlayerInput::host(
            PlayerCommand::CampaignSelectNextMission {
                mission_idx: Some(pseudo_campaign_idx),
            },
        )],
    );
    assert_eq!(
        engine.campaign().next_mission_idx,
        Some(pseudo_campaign_idx)
    );
    step(
        &mut engine,
        vec![PlayerInput::host(
            PlayerCommand::SetMenToBlazonConversionMode { on: true },
        )],
    );
    assert!(engine.is_men_to_blazon_conversion_mode());
    // Let the commit/blazon scenes sweep (their selection clear lands
    // ~25 frames after those posts; 150 frames covers the LockUser
    // scene's unlock restore as well).
    for _ in 0..150 {
        step(&mut engine, Vec::new());
    }
    // Bounded HUD-order loop: select, send the rail message, watch for
    // the admission; if the speech gather ate the walk, re-select and
    // re-post (what a player pressing GoToExit again does).
    let mut admitted = false;
    for _attempt in 0..6 {
        step(
            &mut engine,
            vec![PlayerInput::host(PlayerCommand::SelectPc {
                pc_id: pc,
                append: false,
            })],
        );
        step(
            &mut engine,
            vec![PlayerInput::host(PlayerCommand::DispatchStartupMessage {
                msg: GO_TO_EXIT_STARTUP_MESSAGE,
                arg1: 0,
                arg2: 0,
            })],
        );
        // One walk had its chance (the rail run is ~110 frames; the
        // speech Timer expires within 50..249).
        for _frame in 0..400 {
            step(&mut engine, Vec::new());
            if !engine.campaign().mission_team_indices.is_empty() {
                admitted = true;
                break;
            }
        }
        if admitted {
            break;
        }
    }
    assert!(
        admitted,
        "peasant selected after the blazon settle must be admitted by the deployment zone (bounded re-posts); team stayed {:?} (order {:?}, pos {:?})",
        engine.campaign().mission_team_indices,
        engine.actor_order_type(pc),
        engine
            .get_entity(pc)
            .map(|entity| entity.element_data().position_map())
    );
}

#[test]
#[ignore = "requires full game data via ROBINHOOD_DATA_DIR"]
fn the_deployment_message_records_a_running_move() {
    let (pc, before, after) = press_go_to_exit();
    assert_never_moves(&before, pc, "before the deployment press");

    let running: Vec<_> = after
        .iter()
        .filter(|frame| frame.order == Some(OrderType::RunningUpright))
        .collect();
    assert!(
        !running.is_empty(),
        "the script recorded RecordMove(..., 1); the actor must run, observed {:?}",
        after.iter().map(|frame| frame.order).collect::<Vec<_>>()
    );
    for frame in &running {
        assert_eq!(
            frame.action_state,
            ActionState::MovingFast,
            "a recorded speed 1 must move the actor fast, not walk"
        );
    }
    assert!(
        after
            .iter()
            .position(|frame| frame.order == Some(OrderType::RunningUpright))
            < after
                .iter()
                .position(|frame| frame.order == Some(OrderType::WalkingUpright)),
        "the deployment run must precede the zone's walk-back, observed {:?}",
        after.iter().map(|frame| frame.order).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "requires full game data via ROBINHOOD_DATA_DIR"]
fn the_full_deployment_zone_records_a_walking_move() {
    let (pc, before, after) = press_go_to_exit();
    assert_never_moves(&before, pc, "before the deployment press");

    let walked_out = after
        .iter()
        .position(|frame| frame.order == Some(OrderType::WalkingUpright))
        .unwrap_or_else(|| {
            panic!(
                "the deployment zone records RecordMove(..., 0) for an arriving PC; \
                 no walk followed the run, observed {:?}",
                after.iter().map(|frame| frame.order).collect::<Vec<_>>()
            )
        });
    assert!(
        after[..walked_out]
            .iter()
            .any(|frame| frame.order == Some(OrderType::RunningUpright)),
        "{pc:?} must run into the zone before the zone walks it out"
    );
    assert_eq!(
        after[walked_out].action_state,
        ActionState::Moving,
        "a recorded speed 0 must walk the actor, not run it"
    );
    assert!(
        after[walked_out..]
            .iter()
            .take_while(|frame| frame.order != Some(OrderType::WaitingUpright))
            .all(|frame| frame.action_state != ActionState::MovingFast),
        "the walk back out must not be re-accelerated to a run"
    );
}
