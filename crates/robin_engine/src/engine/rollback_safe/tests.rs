use super::*;
use crate::engine::SimCommand;

#[test]
fn a_mission_end_command_ends_the_mission_in_the_frame_that_applies_it() {
    use crate::game_operation::{GameCode, MissionResult};
    // WIN is not an instant ending: it marks the win and raises the 235 leave
    // prompt (see win_command_raises_leave_prompt_and_does_not_latch_quit_won).
    for (result, code) in [
        (MissionResult::Lost, GameCode::LevelFailed),
        (MissionResult::Aborted, GameCode::LevelInterrupted),
    ] {
        let (mut engine, assets) = frame_api_fixture();
        // Commands run before the mission phase, so the frame that applies the
        // trigger is the frame that returns the mission's code — the same frame
        // the script's own quit flag would end it in.
        let ending = engine
            .advance_frame(
                &assets,
                SimulationFrameInput::new(vec![PlayerCommand::ForceMissionEnd { result }.into()]),
            )
            .expect("apply the mission-end command");
        assert_eq!(
            ending.events.code, code,
            "{result:?} returns the code its mission-end flag names"
        );
        let mission = engine.inner.mission();
        let latched = match result {
            MissionResult::Won => mission.quit_won,
            MissionResult::Lost => mission.quit_lost,
            MissionResult::Aborted => mission.quit_interrupted,
        };
        assert!(
            latched,
            "{result:?} latches the flag the mission phase reads, so the terminal flow \
             and the campaign handoff are the ones a script-driven end reaches"
        );
        // One attempt records one outcome: the same decision arriving again is
        // a no-op rather than a second ending.
        assert!(
            engine
                .inner
                .end_mission(result)
                .expect_err("the mission already ended")
                .contains("already ended")
        );
    }
}

#[test]
fn win_command_raises_leave_prompt_and_does_not_latch_quit_won() {
    use crate::engine::HostSignal;
    use crate::game_operation::{GameCode, MissionResult};

    let (mut engine, assets) = frame_api_fixture();
    // Every WIN surface (in-game console, WINNER alias, /mission-result)
    // stages this one authoritative command. It must behave like a normal
    // win: raise the 235 "leave now" prompt and let the player decide.
    let tick = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![
                PlayerCommand::ForceMissionEnd {
                    result: MissionResult::Won,
                }
                .into(),
            ]),
        )
        .expect("apply the WIN command");

    assert_eq!(
        tick.events.code,
        GameCode::LevelInProgress,
        "WIN keeps the mission running until the player accepts the prompt"
    );
    let mission = engine.inner.mission();
    assert!(!mission.quit_won, "WIN must not end the mission outright");
    assert!(
        mission.mission_won,
        "the won state is recorded so the rail's finish badge survives a decline"
    );
    assert!(
        tick.events.has_signal(HostSignal::MissionStatePopup),
        "the 235 leave-mission popup is raised this frame"
    );

    // Declining the prompt (the modal gate's Aborted outcome) must not clear
    // the win: the player can still finish with the badge on a later frame.
    let again = engine
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("the mission keeps running after the prompt is declined");
    assert_eq!(again.events.code, GameCode::LevelInProgress);
    assert!(
        engine.inner.mission().mission_won,
        "badge survives the decline"
    );
    assert!(!engine.inner.mission().quit_won);
}

#[test]
fn harness_scripted_win_is_a_replicated_win_not_a_per_seat_native() {
    use crate::engine::HostSignal;
    use crate::game_operation::GameCode;
    use crate::player_command::{PlayerCommand, PlayerId};

    // H38: `HarnessScriptedWin` is the replicated form of the per-seat
    // `HarnessMarkMissionWon` native. It must mark the win exactly as a scripted
    // `win(true)` does — raise the 235 leave prompt and keep the mission running
    // until the player confirms — so both seats that apply the one command freeze
    // on the same frame and the replicated leave posts at zero skew.
    let (mut engine, assets) = frame_api_fixture();
    let tick = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![PlayerCommand::HarnessScriptedWin.into()]),
        )
        .expect("apply the replicated scripted-win command");

    assert_eq!(
        tick.events.code,
        GameCode::LevelInProgress,
        "the scripted win keeps the mission running until the leave is confirmed"
    );
    let mission = engine.inner.mission();
    assert!(
        !mission.quit_won,
        "the scripted win must not end the mission outright"
    );
    assert!(
        mission.mission_won,
        "the won state is recorded so the finish badge survives a decline"
    );
    assert!(
        tick.events.has_signal(HostSignal::MissionStatePopup),
        "the 235 leave-mission popup is raised this frame"
    );

    // A client's copy is refused, exactly as a client's ForceMissionEnd is: a
    // mission end is the session authority's decision, not a peer's.
    let (mut engine, assets) = frame_api_fixture();
    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![SimCommand::new(
                PlayerId(1),
                PlayerCommand::HarnessScriptedWin,
            )]),
        )
        .expect("a client's scripted-win command is refused, not applied");
    assert!(
        !engine.inner.mission().mission_won,
        "a client's scripted win must not latch the host's mission won state"
    );
    let output = engine
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("the mission keeps running");
    assert_eq!(output.events.code, GameCode::LevelInProgress);
}

#[test]
fn only_the_host_seat_ends_a_mission() {
    use crate::game_operation::{GameCode, MissionResult};
    use crate::player_command::{PlayerCommand, PlayerId};
    let (mut engine, assets) = frame_api_fixture();
    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![SimCommand::new(
                PlayerId(1),
                PlayerCommand::ForceMissionEnd {
                    result: MissionResult::Won,
                },
            )]),
        )
        .expect("a client's mission-end command is refused, not applied");
    assert!(
        !engine.inner.mission().quit_won,
        "a client's trigger must not latch the host's mission end"
    );
    let output = engine
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("the mission keeps running");
    assert_eq!(output.events.code, GameCode::LevelInProgress);
}

#[test]
fn presentation_coma_status_uses_exact_campaign_identity() {
    let (mut engine, _) = frame_api_fixture();
    let profile = crate::profiles::CharacterProfileIdx(6);
    engine.inner.mission_domain.campaign.characters = vec![
        crate::campaign::PcDescription {
            character_profile_idx: Some(profile),
            ..Default::default()
        },
        crate::campaign::PcDescription {
            character_profile_idx: Some(profile),
            status: crate::pc_status::PcStatus {
                in_coma: true,
                ..Default::default()
            },
            ..Default::default()
        },
    ];
    let mut pc = crate::element::PcData {
        profile_index: profile,
        campaign_description_index: Some(1),
        list_index: 0,
        ..Default::default()
    };
    let view = engine.presentation_view();
    assert!(view.pc_description_for_pc_data(&pc).unwrap().status.in_coma);
    pc.campaign_description_index = Some(0);
    assert!(!view.pc_description_for_pc_data(&pc).unwrap().status.in_coma);
    pc.campaign_description_index = None;
    assert!(view.pc_description_for_pc_data(&pc).is_none());
}

#[test]
fn engine_serde_facade_preserves_exact_wire_shape_and_roundtrip_hash() {
    let (engine, assets) = frame_api_fixture();
    let historical_bytes = serde_json::to_vec(&engine.inner).expect("historical inner codec");
    let bytes = serde_json::to_vec(&engine).expect("authoritative facade codec");
    assert_eq!(bytes, historical_bytes);
    let decoded: Engine = serde_json::from_slice(&bytes).expect("decode facade snapshot");
    assert!(!decoded.bootstrap_open);
    let restored = Engine::adopt_authoritative_snapshot(decoded, &assets)
        .expect("attach decoded snapshot resources");
    assert_eq!(serde_json::to_vec(&restored).unwrap(), bytes);
    assert_eq!(
        crate::replay::state_hash(&restored),
        crate::replay::state_hash(&engine)
    );
}

#[test]
fn bootstrap_authority_is_not_snapshot_state() {
    let (mut engine, assets) = frame_api_fixture();
    assert!(engine.bootstrap_open);
    assert!(!engine.clone().bootstrap_open);
    let decoded = Engine::decode_native_snapshot(&engine.encode_native_snapshot()).unwrap();
    assert!(!decoded.bootstrap_open);
    let restored = Engine::from_persisted_state(engine.capture_persisted_state().unwrap());
    assert!(!restored.bootstrap_open);
    // Adoption must also close authority when handed a freshly constructed
    // engine directly, rather than relying on the decoder to have done so.
    let (fresh, _) = frame_api_fixture();
    let adopted = Engine::adopt_authoritative_snapshot(fresh, &assets).unwrap();
    assert!(!adopted.bootstrap_open);
    let (fresh, _) = frame_api_fixture();
    let restored = Engine::restore_from_snapshot(
        &mut super::super::HostDisplayState::default(),
        fresh,
        &assets,
    )
    .unwrap();
    assert!(!restored.bootstrap_open);
    let bytes = serde_json::to_vec(&engine).unwrap();
    let decoded: Engine = serde_json::from_slice(&bytes).unwrap();
    assert!(!decoded.bootstrap_open);
    let hash = crate::replay::state_hash(&engine);
    assert_eq!(hash, crate::replay::state_hash(&engine.inner));
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    assert_eq!(crate::replay::state_hash(&engine), hash);
    assert_eq!(serde_json::to_vec(&engine).unwrap(), bytes);
}

#[test]
fn bootstrap_allows_pre_frame_zero_setup_admission() {
    let (mut engine, assets) = frame_api_fixture();
    engine
        .advance_frame(&assets, SimulationFrameInput::no_hourglass())
        .unwrap();
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    assert!(!engine.bootstrap_open);
}

#[test]
fn debrief_completion_preserves_clock_snapshot_and_hash() {
    let (mut engine, _) = frame_api_fixture();
    engine
        .inner
        .mission_domain
        .campaign
        .set_value(crate::campaign::CampaignValue::MissionLength, 23);
    let bytes = serde_json::to_vec(&engine).unwrap();
    let hash = crate::replay::state_hash(&engine);
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::DebriefOnly);
    assert!(!engine.bootstrap_open);
    assert_eq!(
        engine.campaign().values[crate::campaign::CampaignValue::MissionLength],
        23
    );
    assert_eq!(serde_json::to_vec(&engine).unwrap(), bytes);
    assert_eq!(crate::replay::state_hash(&engine), hash);
    for completion in [
        MissionBootstrapCompletion::StartClock,
        MissionBootstrapCompletion::DebriefOnly,
    ] {
        let json = serde_json::to_string(&completion).unwrap();
        assert_eq!(
            serde_json::from_str::<MissionBootstrapCompletion>(&json).unwrap(),
            completion
        );
    }
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn debrief_completion_cannot_later_start_clock() {
    let (mut engine, _) = frame_api_fixture();
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::DebriefOnly);
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn bootstrap_cannot_be_finished_twice() {
    let (mut engine, _) = frame_api_fixture();
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn bootstrap_cannot_be_reopened_by_clone() {
    let (engine, _) = frame_api_fixture();
    engine
        .clone()
        .finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn bootstrap_cannot_be_reopened_by_deserialization() {
    let (engine, _) = frame_api_fixture();
    let mut decoded: Engine =
        serde_json::from_value(serde_json::to_value(engine).unwrap()).unwrap();
    decoded.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn bootstrap_cannot_be_reopened_by_snapshot_adoption() {
    let (engine, assets) = frame_api_fixture();
    Engine::adopt_authoritative_snapshot(engine, &assets)
        .unwrap()
        .finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn first_hourglass_closes_bootstrap_even_without_explicit_finish() {
    let (mut engine, assets) = frame_api_fixture();
    engine
        .advance_frame(&assets, SimulationFrameInput::new(Vec::new()))
        .unwrap();
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

#[test]
fn post_initialize_without_vm_records_the_stage_for_replay() {
    let (mut live, assets) = frame_api_fixture();
    assert!(live.inner.scripts.mission.is_none());
    live.inner.control.sim_config.script_enabled = true;
    let mut replay = live.clone();
    let output = live
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_post_initialize(true),
        )
        .unwrap();
    let recorded_stage = output.post_initialize_events.is_some();
    assert!(
        recorded_stage,
        "the latch mutation must be recorded even without VM effects"
    );
    assert_eq!(live.parity_game_ui_state()["post_initialized"], true);
    let replay_output = replay
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_post_initialize(recorded_stage),
        )
        .unwrap();
    assert_eq!(replay_output.state_hash, output.state_hash);
    assert_eq!(replay.parity_game_ui_state(), live.parity_game_ui_state());
    assert!(
        live.advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_post_initialize(true)
        )
        .unwrap()
        .post_initialize_events
        .is_none()
    );
}

#[test]
fn bootstrap_accepts_an_imported_nonzero_initial_frame() {
    let (mut engine, _) = frame_api_fixture();
    let mut imported = engine.inner.clone_authoritative_state();
    imported.control.frame_counter = 98_765;
    imported
        .mission_domain
        .campaign
        .set_value(crate::campaign::CampaignValue::MissionLength, 23);
    engine.install_legacy_adoption_inner(imported);
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    assert_eq!(engine.frame_counter(), 98_765);
    assert_eq!(
        engine.campaign().values[crate::campaign::CampaignValue::MissionLength],
        0
    );
    assert!(!engine.bootstrap_open);
}

#[test]
#[should_panic(expected = "mission bootstrap authority is closed")]
fn legacy_adoption_cannot_reopen_finished_bootstrap() {
    let (mut engine, _) = frame_api_fixture();
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    let (fresh, _) = frame_api_fixture();
    engine.install_legacy_adoption_inner(fresh.inner);
    engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
}

/// D12 / #83: full-hash equality when the same teleport is applied at its
/// target frame N on one seat and a frame late (N+1) on the other. The fade
/// countdown and star-titbit ids derive from the command's authoritative
/// target frame, sequence ids from the ordinary allocator after the late seat
/// rewinds its target-frame fallbacks, and star phases from the authoritative
/// execution frame. Both seats reach the same `EngineInner::state_hash` at the
/// same absolute frame — see `docs/slop/teleport-late-input-desync.md`.
#[test]
fn teleport_fade_state_matches_at_target_frame_despite_one_frame_apply_lag() {
    use crate::coordinates::MapPoint;
    use crate::element::{ActorPc, Entity, PcData};

    fn fixture_with_selected_pc() -> (Engine, LevelAssets) {
        let (mut engine, mut assets) = frame_api_fixture();
        std::sync::Arc::make_mut(&mut assets.profile_manager)
            .characters
            .push(crate::profiles::CharacterProfile::default());
        let pc = engine.inner.add_test_entity(Entity::Pc(ActorPc {
            element: Default::default(),
            actor: Default::default(),
            human: Default::default(),
            pc: PcData::default(),
        }));
        engine.inner.world.pc_ids.push(pc);
        engine.inner.players.seats[0].selection.push(pc);
        engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
        (engine, assets)
    }

    const TARGET: u32 = 42;
    let command = PlayerCommand::TeleportSelectedToPoint {
        dest: MapPoint::new(253.0, 380.0),
        layer: 0,
        sector: None,
        target_frame: Some(TARGET),
    };
    let (mut forward, assets) = fixture_with_selected_pc();
    let (mut replayed, _) = fixture_with_selected_pc();

    for _ in 0..TARGET - 1 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame before teleport");
        replayed
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("replay frame before teleport");
    }
    forward
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![command.clone().into()]),
        )
        .expect("host teleport executes on its target frame");
    replayed
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("lagging seat's frame before the late teleport");
    replayed
        .advance_frame(&assets, SimulationFrameInput::new(vec![command.into()]))
        .expect("late teleport input applied a frame after its target");
    for _ in 0..8 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame after teleport");
    }
    for _ in 0..7 {
        replayed
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("replay frame after teleport");
    }

    assert_eq!(
        crate::replay::state_hash(&forward),
        crate::replay::state_hash(&replayed),
        "a one-frame-late teleport must not desync authoritative state"
    );
}

/// D12 / #83, round 2: two selected PCs teleported by one command at its
/// target frame N on one engine and a frame late (N+1) on the other must reach
/// the same full `EngineInner::state_hash` at N+8. Round 1 anchored both PCs
/// at `SequenceId(target_frame)`, which collides with older fallbacks as soon
/// as the allocator issues more than one sequence per frame: the displaced
/// fallbacks land at frame-dependent ids and the two seats diverge. The fix
/// rebases the late seat's target-frame fallbacks and launches both PCs
/// through the ordinary allocator on each seat — see
/// `docs/slop/teleport-late-input-desync.md`.
#[test]
fn two_pc_teleport_matches_at_target_frame_despite_one_frame_apply_lag() {
    use crate::coordinates::MapPoint;
    use crate::element::{ActorPc, Entity, PcData};

    fn fixture_with_two_selected_pcs() -> (Engine, LevelAssets) {
        let (mut engine, mut assets) = frame_api_fixture();
        let profiles = std::sync::Arc::make_mut(&mut assets.profile_manager);
        profiles
            .characters
            .push(crate::profiles::CharacterProfile::default());
        profiles
            .characters
            .push(crate::profiles::CharacterProfile::default());
        for _ in 0..2 {
            let pc = engine.inner.add_test_entity(Entity::Pc(ActorPc {
                element: Default::default(),
                actor: Default::default(),
                human: Default::default(),
                pc: PcData::default(),
            }));
            engine.inner.world.pc_ids.push(pc);
            engine.inner.players.seats[0].selection.push(pc);
        }
        engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
        (engine, assets)
    }

    const TARGET: u32 = 42;
    let command = PlayerCommand::TeleportSelectedToPoint {
        dest: MapPoint::new(253.0, 380.0),
        layer: 0,
        sector: None,
        target_frame: Some(TARGET),
    };
    let (mut forward, assets) = fixture_with_two_selected_pcs();
    let (mut replayed, _) = fixture_with_two_selected_pcs();

    for _ in 0..TARGET - 1 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame before teleport");
        replayed
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("replay frame before teleport");
    }
    forward
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![command.clone().into()]),
        )
        .expect("host teleport executes on its target frame");
    replayed
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("lagging seat's frame before the late teleport");
    replayed
        .advance_frame(&assets, SimulationFrameInput::new(vec![command.into()]))
        .expect("late teleport input applied a frame after its target");
    for _ in 0..8 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame after teleport");
    }
    for _ in 0..7 {
        replayed
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("replay frame after teleport");
    }

    assert_eq!(
        crate::replay::state_hash(&forward),
        crate::replay::state_hash(&replayed),
        "a one-frame-late two-PC teleport must not desync authoritative state"
    );
}

/// D21 / #128: the replicated LeaveMissionNow command path must converge when
/// the host's `QuitMissionRequested` echo is applied a frame late by a
/// predicting seat. A scripted win latches `mission_won`; the leave decision
/// turns it into `quit_won`, and the next hourglass sets `terminal_outcome`.
/// The frame counter, mission clock, titbit display phase and achievement
/// trackers are all hashed state. When the terminal freeze stopped them at
/// the frame the leave command happened to land, a one-frame-late echo left
/// the two seats permanently desynced (the frame-75 state-hash mismatch).
/// Both engines here reach the same absolute frame; only the leave command's
/// application frame differs by one, as it does under late-input rollback.
#[test]
fn leave_mission_request_converges_when_the_leave_command_is_applied_a_frame_late() {
    use crate::game_operation::MissionResult;

    use crate::coordinates::WorldPoint3D;
    use crate::element::{ActorPc, Entity, PcData};
    use crate::sound::PlayingSource;
    use crate::titbit::{ElementHandle, TitbitKind};

    fn seed_frame_driven_state(engine: &mut Engine, assets: &mut LevelAssets) {
        std::sync::Arc::make_mut(&mut assets.profile_manager)
            .characters
            .push(crate::profiles::CharacterProfile::default());
        let pc = engine.inner.add_test_entity(Entity::Pc(ActorPc {
            element: Default::default(),
            actor: Default::default(),
            human: Default::default(),
            pc: PcData::default(),
        }));
        engine.inner.world.pc_ids.push(pc);
        engine.inner.players.seats[0].selection.push(pc);
        engine.inner.control.chorus_timer = 7;
        engine
            .inner
            .feedback
            .sound_sim
            .playing_sources
            .push(PlayingSource {
                source_index: 3,
                finish_frame: 60,
            });
        engine.inner.feedback.titbit_manager.add_titbit(
            WorldPoint3D::new(10.0, 20.0, 0.0),
            0,
            TitbitKind::UnconsciousStar,
            None::<ElementHandle>,
            8,
            None::<ElementHandle>,
            false,
            None,
            true,
            Some(1.0),
            Some(0),
        );
        engine
            .inner
            .feedback
            .cutscene_camera
            .display
            .background_transform
            .zoom_count = 3;
    }

    const TARGET: u32 = 42;
    let win = PlayerCommand::ForceMissionEnd {
        result: MissionResult::Won,
    };
    let leave = PlayerCommand::QuitMissionRequested;
    let (mut forward, mut assets) = frame_api_fixture();
    seed_frame_driven_state(&mut forward, &mut assets);
    let (mut replayed, mut replay_assets) = frame_api_fixture();
    seed_frame_driven_state(&mut replayed, &mut replay_assets);
    assert_eq!(
        crate::replay::state_hash(&forward),
        crate::replay::state_hash(&replayed),
        "seeded engines must start identical"
    );
    let replay_assets = &replay_assets;

    for _ in 0..TARGET - 1 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame before the scripted win");
        replayed
            .advance_frame(replay_assets, SimulationFrameInput::default())
            .expect("replay frame before the scripted win");
    }
    forward
        .advance_frame(&assets, SimulationFrameInput::new(vec![win.clone().into()]))
        .expect("forward applies the scripted win at its target frame");
    replayed
        .advance_frame(replay_assets, SimulationFrameInput::new(vec![win.into()]))
        .expect("replay applies the scripted win at its target frame");
    for _ in 0..3 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward leave-prompt frame");
        replayed
            .advance_frame(replay_assets, SimulationFrameInput::default())
            .expect("replay leave-prompt frame");
    }
    // The host's leave decision lands on its target frame; the lagging seat
    // reconstructs the same command one frame later.
    forward
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![leave.clone().into()]),
        )
        .expect("host leave decision on its target frame");
    replayed
        .advance_frame(replay_assets, SimulationFrameInput::default())
        .expect("lagging seat's frame before the late leave decision");
    replayed
        .advance_frame(replay_assets, SimulationFrameInput::new(vec![leave.into()]))
        .expect("late leave decision applied a frame after its target");
    for _ in 0..8 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame after the leave decision");
    }
    for _ in 0..7 {
        replayed
            .advance_frame(replay_assets, SimulationFrameInput::default())
            .expect("replay frame after the late leave decision");
    }

    let forward_hash = crate::replay::state_hash(&forward);
    let replayed_hash = crate::replay::state_hash(&replayed);
    assert_eq!(
        forward_hash, replayed_hash,
        "a one-frame-late leave decision must not desync authoritative state \
         (forward={forward_hash:016x}, replayed={replayed_hash:016x})"
    );
}

/// D21 / #128: the achievement attestation mutates hashed EngineInner
/// state. Once it is carried by an authoritative command, a seat that
/// replays it a frame late reaches the same full state hash at the same
/// absolute frame as the host's forward tick.
#[test]
fn attestation_command_converges_when_applied_by_a_late_rewound_seat() {
    use crate::achievement::AchievementRunContext;
    use crate::campaign_history::MissionAttemptOutcome;
    use crate::profiles::ProfileManager;

    fn fixture() -> (EngineInner, LevelAssets, ProfileManager) {
        let mut assets = super::super::LevelAssets::new();
        let mut profiles = ProfileManager::new();
        profiles.missions.push(crate::profiles::MissionProfile {
            mission_filename: "H01_Lin_VL".into(),
            ..Default::default()
        });
        std::sync::Arc::make_mut(&mut assets.profile_manager).missions = profiles.missions.clone();
        let mut engine = EngineInner::new();
        engine
            .mission_domain
            .campaign
            .missions
            .push(crate::mission::Mission {
                profile_idx: Some(0),
                ..crate::mission::Mission::new()
            });
        engine.mission_domain.campaign.current_mission_idx = Some(0);
        let mut results = crate::achievement::MissionAchievementState::from_mission_start();
        results
            .record_evaluation(
                crate::achievement::AchievementId::CleanHands,
                crate::achievement::AchievementEvaluation::Earned,
            )
            .unwrap();
        engine.mission_domain.campaign.record_mission_attempt(
            0,
            MissionAttemptOutcome::Won,
            Some(100),
            Some(7),
            60,
            crate::engine::SimConfig::default(),
            &crate::engine::MissionStat::default(),
            Some(*results.finalize_success()),
        );
        (engine, assets, profiles)
    }

    let (mut inner, _assets, profiles) = fixture();
    inner.mission_domain.achievements.finalize_success();
    let (key, policy, context) = inner
        .mission_achievement_attestation_facts(AchievementRunContext::default(), &profiles)
        .expect("fixture has an attested win attempt");
    // Both seats apply the same authoritative command facts. A rollback
    // replays it identically because no host-local state is consulted.
    let mut forward = inner.clone_authoritative_state();
    let mut replayed = inner.clone_authoritative_state();
    for engine in [&mut forward, &mut replayed] {
        engine.apply_mission_achievement_attestation(key, policy, context, &profiles);
    }
    assert_eq!(
        crate::replay::state_hash(&forward),
        crate::replay::state_hash(&replayed),
        "an authoritative attestation must converge at the same absolute frame"
    );
    for engine in [&forward, &replayed] {
        assert!(
            engine
                .mission_domain
                .achievements
                .history_promotion_attempted()
        );
        assert!(
            engine.mission_domain.campaign.missions[0]
                .attempt_history
                .attempts()[0]
                .achievement_attestation()
                .is_some()
        );
    }
}

/// H1 discriminator (H39 frame-25 generation-start desyncs): a seat
/// whose story barrier engages late predicts live hourglass ticks for
/// frames the host spends paused. Paused admissions (`no_hourglass`)
/// still apply commands/facts and drain side effects, so they must be
/// state-neutral: extra paused admissions interleaved at the same
/// engine frame must not change the state once both seats reach frame
/// 25 by live ticks.
#[test]
fn paused_admission_asymmetry_does_not_change_state_at_frame_25() {
    let (mut paused_seat, assets) = frame_api_fixture();
    let (mut live_seat, _) = frame_api_fixture();
    for _frame in 1..=25 {
        live_seat
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
        paused_seat
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
        if _frame <= 3 {
            // The frozen seat re-admits the same timeline frame as
            // paused (no-hourglass) admissions while its barrier holds.
            paused_seat
                .advance_frame_without_hash(&assets, SimulationFrameInput::no_hourglass())
                .unwrap();
        }
    }
    let paused_domains = crate::replay::state_hash_domains(&paused_seat.inner);
    let live_domains = crate::replay::state_hash_domains(&live_seat.inner);
    assert_eq!(
        paused_domains, live_domains,
        "paused-vs-live admission asymmetry over frames 1..3 must not \
         change any hashed domain at frame 25 (H1)"
    );
    assert_eq!(
        crate::replay::state_hash(&paused_seat.inner),
        crate::replay::state_hash(&live_seat.inner)
    );
}

/// H2 discriminator (H39 frame-25 generation-start desyncs): the peer
/// adopts the host's frame-0 snapshot before BeginSim. Adoption must
/// be a no-op on hashed state, and the adopted engine must then track
/// a never-adopted twin for 25 live ticks. The synthetic fixture
/// constructs both engines identically, so this can only falsify
/// adoption residue; it cannot reproduce construction divergence.
#[test]
fn snapshot_adoption_leaves_no_residue_over_first_25_ticks() {
    let (host, assets) = frame_api_fixture();
    let snapshot = host.encode_native_snapshot();
    let decoded = Engine::decode_native_snapshot(&snapshot).expect("adopt frame-0 snapshot");
    let mut adopted =
        Engine::adopt_authoritative_snapshot(decoded, &assets).expect("attach decoded snapshot");
    let (mut pristine, _) = frame_api_fixture();
    assert_eq!(
        crate::replay::state_hash(&adopted.inner),
        crate::replay::state_hash(&pristine.inner),
        "adoption itself must not change hashed state"
    );
    for _frame in 1..=25 {
        adopted
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
        pristine
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
    }
    let adopted_domains = crate::replay::state_hash_domains(&adopted.inner);
    let pristine_domains = crate::replay::state_hash_domains(&pristine.inner);
    assert_eq!(
        adopted_domains, pristine_domains,
        "adopted engine must track its pristine twin for 25 ticks (H2)"
    );
}

/// H2b discriminator: the host finishes bootstrap (`StartClock`,
/// which resets `MissionLength`) before publishing its frame-0
/// snapshot, so the published bytes already carry the reset value.
/// The peer adopts those bytes and never runs its own reset. If the
/// reset instead leaked around publication, the adopted engine
/// would carry the pre-reset accumulator while the host ticks from
/// zero, diverging in the campaign domain within 25 frames.
#[test]
fn host_bootstrap_reset_is_published_before_frame_zero_adoption() {
    let (mut host, assets) = frame_api_fixture();
    host.inner
        .mission_domain
        .campaign
        .set_value(crate::campaign::CampaignValue::MissionLength, 23);
    host.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
    let snapshot = host.encode_native_snapshot();
    let decoded = Engine::decode_native_snapshot(&snapshot).expect("decode frame-0 snapshot");
    let mut adopted =
        Engine::adopt_authoritative_snapshot(decoded, &assets).expect("attach frame-0 snapshot");
    assert_eq!(
        adopted
            .inner
            .mission_domain
            .campaign
            .get_value(crate::campaign::CampaignValue::MissionLength),
        0,
        "published frame-0 snapshot must carry the reset MissionLength"
    );
    for _frame in 1..=25 {
        host.advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
        adopted
            .advance_frame_without_hash(&assets, SimulationFrameInput::default())
            .unwrap();
    }
    assert_eq!(
        crate::replay::state_hash_domains(&adopted.inner),
        crate::replay::state_hash_domains(&host.inner),
        "adopted engine must track the host for 25 ticks after publication (H2b)"
    );
}

fn frame_api_fixture() -> (Engine, LevelAssets) {
    let mut assets = LevelAssets::new();
    let sim_config = SimConfig {
        script_enabled: false,
        ignore_default_loose: true,
        ..Default::default()
    };
    let engine = Engine::new_for_test_with_simulation(
        1024.0,
        768.0,
        Campaign::default(),
        &mut assets,
        0xF4A6_E001,
        sim_config,
    )
    .expect("construct frame API fixture");
    (engine, assets)
}

#[test]
fn tick_admission_crosses_pending_arrow_refresh_before_hourglass() {
    use crate::coordinates::WorldPoint3D;
    use crate::element::{
        ElementData, ElementKind, ElementProjectile, Entity, ObjectData, ObjectType, ProjectileData,
    };

    let (mut engine, assets) = frame_api_fixture();
    let mut element = {
        let mut initial_element = ElementData::default();
        initial_element.kind = ElementKind::ObjectProjectile;
        initial_element.active = true;
        initial_element
    };
    element
        .sprite
        .position_iface
        .set_old_position(WorldPoint3D::new(-1.0, 0.0, 0.0));
    let arrow = engine
        .inner
        .add_test_entity(Entity::Projectile(ElementProjectile {
            element,
            object: ObjectData {
                object_type: ObjectType::Arrow,
                ..Default::default()
            },
            projectile: ProjectileData {
                flying: true,
                falling: true,
                falling_direction: 6,
                ..Default::default()
            },
        }));
    engine.inner.control.arrow_refresh_pending = true;

    engine
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("admit simulation tick");

    let Entity::Projectile(arrow) = engine.inner.ent(arrow) else {
        unreachable!()
    };
    // The admitted refresh was crossed (the sprite assertions below see
    // it); this tick then schedules the following presentation refresh.
    assert!(engine.inner.control.arrow_refresh_pending);
    assert_eq!(arrow.element.sprite.current_row, 6);
    assert!((3..=5).contains(&arrow.element.sprite.current_frame));
    assert_eq!(arrow.projectile.falling_direction, 4);
}

#[test]
fn no_hourglass_admission_leaves_arrow_refresh_pending() {
    let (mut engine, assets) = frame_api_fixture();
    engine.inner.control.arrow_refresh_pending = true;

    engine
        .advance_frame(&assets, SimulationFrameInput::no_hourglass())
        .expect("admit no-hourglass boundary");

    assert!(engine.inner.control.arrow_refresh_pending);
}

fn typed_sentinel_snapshot_fixture() -> (Engine, EntityId) {
    let mut inner = EngineInner::new();
    let mut ai = crate::ai_enemy::EnemyAi::new(0);
    ai.base.primary_target = Some(crate::ai::AiEntityHandle::new(0));
    ai.base.seek_position.sector = Some(crate::position_interface::SectorHandle::from_number(
        crate::sector::SectorNumber::new(-1),
    ));
    ai.base.initial_position.sector = Some(
        crate::position_interface::SectorHandle::new(23)
            .unwrap()
            .with_arena_index(crate::fast_find_grid::SectorIndex::new(0).unwrap()),
    );
    ai.base.detached_patrol_path_status = crate::ai::DetachedPatrolPathStatus {
        hiking_path_index: crate::ai::PathId::new(3),
        current_waypoint_index: 5,
        last_waypoint_index: 7,
        forward: false,
        history: vec![crate::ai::PathHistoryEntry {
            position: crate::ai::Position::default(),
            direction: 9,
            distance: 11,
        }],
    };
    let id = inner.add_test_entity(crate::element::Entity::Soldier(
        crate::element::ActorSoldier {
            element: {
                let mut initial_element = crate::element::ElementData::default();
                initial_element.kind = crate::element::ElementKind::ActorSoldier;
                initial_element
            },
            actor: Default::default(),
            human: Default::default(),
            npc: {
                crate::element::NpcData {
                    ai: crate::element::AiActorData {
                        ai_brain: crate::element::AiBrain::Enemy(Box::new(ai)),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            },
            soldier: crate::element::SoldierData {
                cached_camp: crate::element::Camp::Lacklandists,
                ..Default::default()
            },
        },
    ));
    assert_eq!(id.index(), 0, "fixture must occupy live arena slot zero");
    (
        Engine {
            inner,
            bootstrap_open: false,
        },
        id,
    )
}

fn assert_typed_sentinel_snapshot(engine: &Engine, id: EntityId) {
    let ai = engine.inner.enemy(id);
    assert_eq!(
        ai.base.primary_target,
        Some(crate::ai::AiEntityHandle::new(0))
    );
    let signed_sector = ai.base.seek_position.sector.unwrap();
    assert_eq!(signed_sector.number().get(), -1);
    assert_eq!(signed_sector.arena_index(), None);
    let exact_sector = ai.base.initial_position.sector.unwrap();
    assert_eq!(exact_sector.number().get(), 23);
    assert_eq!(
        exact_sector.arena_index(),
        crate::fast_find_grid::SectorIndex::new(0)
    );
    let detached = &ai.base.detached_patrol_path_status;
    assert_eq!(detached.hiking_path_index, crate::ai::PathId::new(3));
    assert_eq!(detached.current_waypoint_index, 5);
    assert_eq!(detached.last_waypoint_index, 7);
    assert!(!detached.forward);
    assert_eq!(detached.history.len(), 1);
    assert_eq!(detached.history[0].direction, 9);
    assert_eq!(detached.history[0].distance, 11);
}

fn sherwood_trading_frame_fixture() -> (Engine, LevelAssets) {
    use crate::element::{ElementBonus, ElementData, ElementKind, Entity, ObjectData};
    use crate::mission::Mission;
    use crate::profiles::{Action, MissionLocation, MissionProfile, ProfileManager};

    let mut profiles = ProfileManager::default();
    profiles.missions.push(MissionProfile {
        location: MissionLocation::Sherwood,
        ..MissionProfile::default()
    });
    let mut assets = LevelAssets {
        profile_manager: std::sync::Arc::new(profiles),
        ..LevelAssets::default()
    };
    let mut campaign = Campaign::default();
    campaign.missions.push(Mission {
        profile_idx: Some(0),
        ..Mission::default()
    });
    campaign.current_mission_idx = Some(0);
    let mut engine = Engine::new_for_test_with_simulation(
        1024.0,
        768.0,
        campaign,
        &mut assets,
        0x7A4D_E001,
        SimConfig {
            sherwood_trading: true,
            script_enabled: false,
            ignore_default_loose: true,
            ..SimConfig::default()
        },
    )
    .expect("construct Sherwood trading frame fixture");
    engine
        .inner
        .world
        .entities
        .push(Some(Entity::Bonus(ElementBonus {
            element: {
                let mut initial_element = ElementData::default();
                initial_element.kind = ElementKind::ObjectBonus;
                initial_element.active = true;
                initial_element
            },
            object: ObjectData {
                associated_action: Action::Bow,
                quantity: 1,
                ..ObjectData::default()
            },
        })));
    (engine, assets)
}

#[test]
fn paused_post_boundary_trade_delivers_its_receipt_in_the_same_transaction() {
    use crate::sector_production::Type;
    use crate::trading::{TradeOutcome, TradeQuantity};

    let (mut engine, assets) = sherwood_trading_frame_fixture();
    let output = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_post_commands(vec![SimCommand::host(
                PlayerCommand::CampaignSellProductionItem {
                    request_id: 77,
                    prod_type: Type::MakeArrow,
                    quantity: TradeQuantity::One,
                },
            )]),
        )
        .expect("admit paused modal trade");

    assert!(!output.hourglass_ran);
    assert!(output.events.trade_receipts.is_empty());
    let receipts = &output.post_boundary_events.trade_receipts;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].request_id, 77);
    assert!(matches!(
        receipts[0].outcome,
        TradeOutcome::Sold {
            units: 1,
            remaining_stock: 0,
            ..
        }
    ));
}

#[test]
fn item_rules_apply_on_the_command_frame_and_survive_native_snapshot() {
    let (mut engine, assets) = frame_api_fixture();
    let rules = crate::gameplay_config::ItemGameplayConfig {
        apple_combat_interrupt: true,
        wasp_reliable_acquisition: false,
        stone_ground_distraction: true,
        stone_longer_range: false,
        net_selective_immunity: true,
        ale_reliable_distraction: false,
    };
    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![
                PlayerCommand::SetItemGameplayConfig { config: rules }.into(),
            ])
            .with_hourglass(false),
        )
        .expect("item rules command frame");
    assert_eq!(engine.sim_config().item_gameplay, rules);

    let restored = Engine::decode_native_snapshot(&engine.encode_native_snapshot())
        .expect("decode item rules snapshot");
    assert_eq!(restored.sim_config().item_gameplay, rules);
}

#[test]
fn ranked_policy_rejects_timed_and_ambience_noop_commands_in_both_phases() {
    use crate::engine::{RankedSimulationConfigField, SimulationCommandPhase};

    for (command, field) in [
        (
            PlayerCommand::SetTimedMissionsEnabled { enabled: true },
            RankedSimulationConfigField::EnableTimedMissions,
        ),
        (
            PlayerCommand::SetDynamicAmbienceEnabled { enabled: true },
            RankedSimulationConfigField::EnableDynamicAmbience,
        ),
    ] {
        for phase in [
            SimulationCommandPhase::PreHourglass,
            SimulationCommandPhase::PostHourglass,
        ] {
            let (mut engine, assets) = frame_api_fixture();
            let policy = crate::engine::RankedSimulationPolicy::standard_medium();
            let config = policy.expected_config();
            engine.inner.control.sim_config = config;
            engine.inner.control.mission_start_sim_config = config;
            let execution = crate::ranked_resim::RankedExecutionContext::new(policy);
            let ranked_noop = SimCommand::host(command.clone());
            let input = match phase {
                SimulationCommandPhase::PreHourglass => {
                    SimulationFrameInput::new(vec![ranked_noop]).with_hourglass(false)
                }
                SimulationCommandPhase::PostHourglass => {
                    SimulationFrameInput::no_hourglass().with_post_commands(vec![ranked_noop])
                }
            };

            let error = execution
                .advance_frame(&mut engine, &assets, input)
                .expect_err("ranked no-op setting command must be rejected");
            assert_eq!(
                error,
                FrameAdvanceError::RankedSimulationSettingCommandRejected {
                    phase,
                    index: 0,
                    field,
                }
            );
            assert_eq!(engine.sim_config(), config);
        }
    }
}

#[test]
fn installing_original_parity_replay_forces_classic_item_rules() {
    let (mut engine, assets) = frame_api_fixture();
    engine.inner.control.sim_config.item_gameplay =
        crate::gameplay_config::ItemGameplayConfig::default();
    engine.inner.control.sim_config.noise_distraction_feedback = true;
    engine
        .parity_replay_setup()
        .replace_rng_draws(vec![0x1234_5678]);

    assert_eq!(
        engine.sim_config().item_gameplay,
        crate::gameplay_config::ItemGameplayConfig::classic()
    );
    assert!(!engine.sim_config().noise_distraction_feedback);
    assert!(!engine.sim_config().prevent_victory_in_combat);

    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![
                PlayerCommand::SetItemGameplayConfig {
                    config: crate::gameplay_config::ItemGameplayConfig::default(),
                }
                .into(),
                PlayerCommand::SetNoiseDistractionFeedback { enabled: true }.into(),
            ])
            .with_hourglass(false),
        )
        .expect("Original-parity settings command frame");
    assert_eq!(
        engine.sim_config().item_gameplay,
        crate::gameplay_config::ItemGameplayConfig::classic()
    );
    assert!(!engine.sim_config().noise_distraction_feedback);
    assert!(!engine.sim_config().prevent_victory_in_combat);
}

#[test]
fn native_snapshot_decodes_through_the_engine_facade() {
    let (mut engine, _) = frame_api_fixture();
    engine.inner.feedback.cutscene_camera.view_position =
        crate::coordinates::MapPoint::new(73.0, 91.0);
    engine.inner.feedback.cutscene_camera.zoom_factor = 2.0;
    let expected_hash = crate::replay::state_hash(&engine);
    let bytes = engine.encode_native_snapshot();

    let decoded = Engine::decode_native_snapshot(&bytes)
        .expect("decode the native Engine wire layout through the facade");

    assert_eq!(crate::replay::state_hash(&decoded), expected_hash);
    assert_eq!(
        decoded.inner.feedback.cutscene_camera.view_position,
        engine.inner.feedback.cutscene_camera.view_position
    );
    assert_eq!(decoded.inner.feedback.cutscene_camera.zoom_factor, 2.0);
}

#[test]
fn rollback_native_snapshot_round_trips_typed_slot_zero_and_spatial_provenance() {
    std::thread::Builder::new()
        .name("typed-sentinel-rollback-snapshot".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(rollback_native_snapshot_round_trips_typed_slot_zero_and_spatial_provenance_inner)
        .expect("spawn large-stack rollback snapshot test")
        .join()
        .expect("rollback snapshot test panicked");
}

fn rollback_native_snapshot_round_trips_typed_slot_zero_and_spatial_provenance_inner() {
    let (engine, id) = typed_sentinel_snapshot_fixture();
    let bytes = engine.encode_native_snapshot();

    let decoded = Engine::decode_native_snapshot(&bytes).expect("decode rollback snapshot");

    assert_typed_sentinel_snapshot(&decoded, id);
    let present_hash = crate::replay::state_hash(&decoded);
    let mut absent = decoded;
    absent.inner.enemy_mut(id).base.primary_target = None;
    assert_ne!(
        present_hash,
        crate::replay::state_hash(&absent),
        "rollback hashing must distinguish live slot zero from absence"
    );
}

#[test]
fn network_initial_snapshot_round_trips_typed_slot_zero_and_spatial_provenance() {
    std::thread::Builder::new()
        .name("typed-sentinel-network-snapshot".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(network_initial_snapshot_round_trips_typed_slot_zero_and_spatial_provenance_inner)
        .expect("spawn large-stack network snapshot test")
        .join()
        .expect("network snapshot test panicked");
}

fn network_initial_snapshot_round_trips_typed_slot_zero_and_spatial_provenance_inner() {
    let (engine, id) = typed_sentinel_snapshot_fixture();
    let message = crate::multiplayer::NetMsg::InitialSnapshot {
        frame: 37,
        engine_bytes: engine.encode_native_snapshot(),
        state_hash: crate::replay::state_hash(&engine),
    };

    let decoded_message = crate::multiplayer::decode_msg(&crate::multiplayer::encode_msg(&message))
        .expect("decode network message");
    let crate::multiplayer::NetMsg::InitialSnapshot {
        frame,
        engine_bytes,
        state_hash,
    } = decoded_message
    else {
        panic!("network message changed variant")
    };
    assert_eq!(frame, 37);
    assert_eq!(state_hash, crate::replay::state_hash(&engine));
    let decoded = Engine::decode_native_snapshot(&engine_bytes)
        .expect("decode network-carried engine snapshot");
    assert_typed_sentinel_snapshot(&decoded, id);
}

fn pending_drop_ale_seek(
    owner: EntityId,
    destination: crate::coordinates::MapPoint,
    fallback_sector: crate::position_interface::SectorHandle,
) -> crate::sequence::SequenceElement {
    use crate::element::Command;
    use crate::sequence::{MoveFlags, Sequence, SequenceElement, SequenceElementData};

    let mut seek = SequenceElement::new_movement(
        1,
        Command::Seek,
        Some(owner),
        crate::order::OrderType::WalkingUpright,
    );
    seek.point_seek_route_provenance = crate::sequence::PointSeekRouteProvenance::OriginalReplay;
    let SequenceElementData::Movement {
        destination: seek_destination,
        layer,
        sector,
        flags,
        post_seek_sequence,
        ..
    } = &mut seek.data
    else {
        unreachable!()
    };
    *seek_destination = destination;
    *layer = 2;
    *sector = Some(fallback_sector);
    *flags |= MoveFlags::SEEK;
    let mut post_seek = Sequence::new();
    post_seek.append_element(SequenceElement::new(1, Command::DropAle, Some(owner)));
    *post_seek_sequence = Some(post_seek.into_post_seek());
    seek
}

fn recorded_drop_ale_fact(
    actor: EntityId,
    destination: crate::coordinates::MapPoint,
) -> RecordedDropAleRoute {
    RecordedDropAleRoute {
        actor,
        destination,
        goal_sector: crate::sector::SectorNumber::new(0),
        goal_sector_index: crate::fast_find_grid::SectorIndex::new(0)
            .expect("sector index zero is valid"),
        goal_layer: 0,
        recorded_gate_path: crate::gate::RecordedGatePath {
            source_sector: crate::sector::SectorNumber::new(133),
            source_sector_index: crate::fast_find_grid::SectorIndex::new(57),
            source_layer: 11,
            outcome: crate::gate::RecordedGateOutcome::Failure,
        },
    }
}

fn selection_boundary_fixture() -> (Engine, LevelAssets, EntityId, crate::sequence::SequenceId) {
    let (mut engine, mut assets) = frame_api_fixture();
    let mut actions = [crate::profiles::Action::NoAction; crate::profiles::NUMBER_OF_PC_ACTIONS];
    actions[0] = crate::profiles::Action::Net;
    let mut maximum_ammo = [0; crate::profiles::NUMBER_OF_PC_ACTIONS];
    maximum_ammo[0] = 1;
    let mut profiles = crate::profiles::ProfileManager::new();
    profiles
        .missions
        .push(crate::profiles::MissionProfile::default());
    profiles.characters.push(crate::profiles::CharacterProfile {
        actions,
        action_max_ammo: maximum_ammo,
        ..Default::default()
    });
    assets.profile_manager = std::sync::Arc::new(profiles);

    engine
        .inner
        .mission_domain
        .campaign
        .characters
        .push(crate::campaign::PcDescription {
            character_profile_idx: Some(crate::profiles::CharacterProfileIdx(0)),
            instanced: true,
            ..Default::default()
        });
    let pc_id = engine
        .inner
        .add_test_entity(crate::element::Entity::Pc(crate::element::ActorPc {
            element: {
                let mut initial_element = crate::element::ElementData::from_initial_posture(
                    crate::element::Posture::Upright,
                );
                initial_element.kind = crate::element::ElementKind::ActorPc;
                initial_element.active = true;
                initial_element
            },
            actor: crate::element::ActorData::default(),
            human: crate::element::HumanData::default(),
            pc: crate::element::PcData {
                profile_index: crate::profiles::CharacterProfileIdx(0),
                campaign_description_index: Some(0),
                life_points: 50,
                current_action: crate::profiles::Action::Net,
                ..Default::default()
            },
        }));

    let mut wait = crate::sequence::SequenceElement::new_generic(
        1,
        crate::element::Command::WaitTimer,
        Some(pc_id),
    );
    wait.priority = crate::sequence::SequencePriority::Wait;
    let wait_sequence = engine.inner.orders.sequence_manager.insert_element(wait);
    engine
        .inner
        .orders
        .sequence_manager
        .start_sequence_level(wait_sequence);
    engine
        .inner
        .select_sequence_element(pc_id, Some((wait_sequence, 0)));
    engine
        .inner
        .t_element_in_progress(&assets, wait_sequence, 0);
    (engine, assets, pc_id, wait_sequence)
}

#[test]
fn spatial_presentation_sampling_is_absolute_and_authoritative_hashes_are_unchanged() {
    let (mut previous, _, pc_id, _) = selection_boundary_fixture();
    previous
        .inner
        .place(pc_id, crate::coordinates::WorldPoint3D::ZERO);
    let mut current = previous.clone();
    {
        let entity = current.inner.ent_mut(pc_id);
        entity
            .element_data_mut()
            .set_position(crate::coordinates::WorldPoint3D::new(40.0, 60.0, 10.0));
    }
    let previous_hash = crate::replay::state_hash(&previous);
    let current_hash = crate::replay::state_hash(&current);
    let previous_spatial = previous.spatial_presentation_snapshot();
    let current_spatial = current.spatial_presentation_snapshot();
    let mut presentation = PresentationEngine::new(&current);

    presentation.apply_spatial_presentation(&previous_spatial, &current_spatial, 0.25);
    let first_sample_hash = crate::replay::state_hash(&presentation.presentation);
    let sampled = presentation.view().get_entity(pc_id).unwrap();
    assert_eq!(
        sampled.element_data().position(),
        crate::coordinates::WorldPoint3D::new(10.0, 15.0, 2.5)
    );
    assert_eq!(
        sampled.element_data().position_map(),
        crate::coordinates::MapPoint::new(10.0, 12.5)
    );

    presentation.apply_spatial_presentation(&previous_spatial, &current_spatial, 0.25);
    assert_eq!(
        crate::replay::state_hash(&presentation.presentation),
        first_sample_hash,
        "repeating one display sample must be idempotent"
    );
    assert_eq!(crate::replay::state_hash(&previous), previous_hash);
    assert_eq!(crate::replay::state_hash(&current), current_hash);
}

#[test]
fn spatial_presentation_snaps_layer_transitions_and_new_entities() {
    let (previous, _, pc_id, _) = selection_boundary_fixture();
    let mut current = previous.clone();
    {
        let element = current.inner.elem_mut(pc_id);
        element.set_position_map(crate::coordinates::MapPoint::new(64.0, 96.0));
        element.set_layer(1);
    }
    let spawned_id =
        current
            .inner
            .add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
                element: {
                    let mut initial_element = crate::element::ElementData::default();
                    initial_element.kind = crate::element::ElementKind::Fx;
                    initial_element
                },
                fx: Default::default(),
            }));
    current
        .inner
        .place_map(spawned_id, crate::coordinates::MapPoint::new(12.0, 34.0));
    let previous_spatial = previous.spatial_presentation_snapshot();
    let current_spatial = current.spatial_presentation_snapshot();
    let mut presentation = PresentationEngine::new(&current);

    presentation.apply_spatial_presentation(&previous_spatial, &current_spatial, 0.0);

    assert_eq!(
        presentation
            .view()
            .get_entity(pc_id)
            .expect("sampled PC")
            .element_data()
            .position_map(),
        crate::coordinates::MapPoint::new(64.0, 96.0),
        "layer transition must snap rather than sweep"
    );
    assert_eq!(
        presentation
            .view()
            .get_entity(spawned_id)
            .expect("sampled spawned FX")
            .element_data()
            .position_map(),
        crate::coordinates::MapPoint::new(12.0, 34.0),
        "spawned entity must use its current fixed-tick transform"
    );
}

#[test]
fn spatial_presentation_accepts_airborne_projectiles_and_snaps_layer_assignment() {
    use crate::coordinates::WorldPoint3D;
    use crate::element::{ElementData, ElementKind, ElementProjectile, Entity};
    use crate::position_interface::Layer;

    for (before_layer, after_layer) in [(None, None), (None, Some(0)), (Some(0), None)] {
        let (mut previous, _) = frame_api_fixture();
        let id = previous
            .inner
            .add_test_entity(Entity::Projectile(ElementProjectile {
                element: {
                    let mut element = ElementData::default();
                    element.kind = ElementKind::ObjectProjectile;
                    element.active = true;
                    element
                },
                object: Default::default(),
                projectile: Default::default(),
            }));
        let element = previous.inner.elem_mut(id);
        element.set_position(WorldPoint3D::ZERO);
        match before_layer {
            Some(layer) => element.set_layer(layer),
            None => element.clear_layer(),
        }
        let mut current = previous.clone();
        let element = current.inner.elem_mut(id);
        element.set_position(WorldPoint3D::new(40.0, 0.0, 0.0));
        match after_layer {
            Some(layer) => element.set_layer(layer),
            None => element.clear_layer(),
        }
        let previous_hash = crate::replay::state_hash(&previous);
        let current_hash = crate::replay::state_hash(&current);
        let before = previous.spatial_presentation_snapshot();
        let after = current.spatial_presentation_snapshot();
        assert_eq!(
            after.poses[&id].layer,
            after_layer.map(|layer| Layer::new(layer).unwrap())
        );
        let mut presentation = PresentationEngine::new(&current);
        presentation.apply_spatial_presentation(&before, &after, 0.5);
        let view = presentation.view();
        let sampled = view.get_entity(id).unwrap().element_data();
        assert_eq!(
            sampled.position().x,
            if before_layer == after_layer {
                20.0
            } else {
                40.0
            }
        );
        assert_eq!(sampled.optional_layer(), after.poses[&id].layer);
        assert_eq!(crate::replay::state_hash(&previous), previous_hash);
        assert_eq!(crate::replay::state_hash(&current), current_hash);
    }
}

#[test]
fn presentation_diagnostics_cannot_restore_live_presentation_or_simulation() {
    let (engine, _, _, _) = selection_boundary_fixture();
    let presentation = PresentationEngine::new(&engine);
    let diagnostic = serde_json::to_value(&presentation).expect("presentation diagnostic");
    assert_eq!(diagnostic["frame"], engine.frame_counter());
    assert_eq!(diagnostic.as_object().expect("diagnostic object").len(), 2);
    assert!(serde_json::from_value::<PresentationEngine>(diagnostic.clone()).is_err());
    assert!(serde_json::from_value::<Engine>(diagnostic).is_err());
    for view in [engine.presentation_view(), presentation.view()] {
        let diagnostic = serde_json::to_value(view).expect("read-view diagnostic");
        assert_eq!(diagnostic.as_object().expect("diagnostic object").len(), 2);
        assert!(
            serde_json::from_value::<super::super::PresentationView<'_>>(diagnostic.clone())
                .is_err()
        );
        assert!(serde_json::from_value::<Engine>(diagnostic).is_err());
    }
}

#[test]
fn presentation_queries_preserve_fixed_world_results_and_snapshot_bytes() {
    use crate::player_command::PlayerId;
    let (engine, assets, pc, _) = selection_boundary_fixture();
    let snapshot = engine.encode_native_snapshot();
    let hash = crate::replay::state_hash(&engine);
    let presentation = PresentationEngine::new(&engine);
    for view in [engine.presentation_view(), presentation.view()] {
        assert_eq!(view.frame_counter(), engine.frame_counter());
        assert_eq!(view.pc_ids(), engine.pc_ids());
        assert_eq!(view.npc_ids(), engine.npc_ids());
        assert_eq!(view.displayed_pc_ids(), engine.displayed_pc_ids());
        assert_eq!(view.sort_for_minimap(), engine.sort_for_minimap());
        assert_eq!(view.fog_entity_visible(pc), engine.fog_entity_visible(pc));
        assert_eq!(
            view.fog_entity_is_hostile(pc),
            engine.fog_entity_is_hostile(pc)
        );
        assert_eq!(view.mission_won(), engine.mission().mission_won);
        assert_eq!(
            view.more_combat_gestures(),
            engine.sim_config().more_combat_gestures
        );
        assert_eq!(
            view.timed_missions_enabled(),
            engine.sim_config().enable_timed_missions
        );
        assert_eq!(
            view.uses_original_rng_replay(),
            engine.original_rng_replay_cursor().is_some()
        );
        assert_eq!(
            view.get_entity(pc).unwrap().element_data().position(),
            engine.pos_of(pc)
        );
        assert_eq!(
            view.active_entity_positions().collect::<Vec<_>>(),
            engine.active_entity_positions().collect::<Vec<_>>()
        );
        assert_eq!(
            view.hero_selection(PlayerId::HOST),
            engine.hero_selection(PlayerId::HOST)
        );
        assert_eq!(
            view.tactical_selection(PlayerId::HOST),
            engine.tactical_selection(PlayerId::HOST)
        );
        assert_eq!(
            view.selected_action_for_seat(PlayerId::HOST),
            engine.selected_action_for_seat(PlayerId::HOST)
        );
        assert_eq!(
            view.planned_action_for_seat(PlayerId::HOST),
            engine.planned_action_for_seat(PlayerId::HOST)
        );
        assert_eq!(
            view.compute_display_order().ids,
            engine.compute_display_order().ids
        );
        assert_eq!(
            format!("{:?}", view.minimap_dot_info(pc, &assets)),
            format!("{:?}", engine.minimap_dot_info(pc, &assets))
        );
        assert_eq!(
            serde_json::to_value(view.campaign()).unwrap(),
            serde_json::to_value(engine.campaign()).unwrap()
        );
    }
    assert_eq!(engine.encode_native_snapshot(), snapshot);
    assert_eq!(crate::replay::state_hash(&engine), hash);
}

fn adjacent_select_and_cancel(pc_id: EntityId) -> Vec<SimCommand> {
    vec![
        SimCommand::from(PlayerCommand::SelectPc {
            pc_id,
            append: false,
        }),
        SimCommand::from(PlayerCommand::CancelAction { pc_id }),
    ]
}

#[test]
fn original_parity_frame_preserves_pre_and_post_command_boundaries() {
    for post_hourglass in [false, true] {
        let (mut engine, assets, pc_id, wait_sequence) = selection_boundary_fixture();
        let commands = adjacent_select_and_cancel(pc_id);
        let frame = if post_hourglass {
            SimulationFrameInput::no_hourglass().with_post_commands(commands)
        } else {
            SimulationFrameInput::new(commands).with_hourglass(false)
        };
        engine
            .parity_replay_setup()
            .advance_frame(&assets, frame)
            .expect("advance Original parity frame");

        assert_eq!(
            engine
                .inner
                .orders
                .sequence_manager
                .get_element(wait_sequence, 0)
                .expect("interrupted wait remains inspectable")
                .state,
            crate::sequence::SequenceState::Interrupted,
            "{}-hourglass commands must remain independent recorded siblings",
            if post_hourglass { "post" } else { "pre" },
        );
    }
}

#[test]
fn ordinary_frame_keeps_live_nested_selection_inference() {
    let (mut engine, assets, pc_id, wait_sequence) = selection_boundary_fixture();

    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(adjacent_select_and_cancel(pc_id)).with_hourglass(false),
        )
        .expect("advance ordinary frame");

    assert_eq!(
        engine
            .inner
            .orders
            .sequence_manager
            .get_element(wait_sequence, 0)
            .expect("live wait remains inspectable")
            .state,
        crate::sequence::SequenceState::InProgress,
        "ordinary admission must retain its existing nested-selection heuristic",
    );
}

#[test]
fn frame_api_matches_legacy_command_then_hourglass_boundary() {
    let (engine, assets) = frame_api_fixture();
    let mut legacy = engine.clone();
    let mut framed = engine;
    let commands = vec![PlayerInput::host(
        PlayerCommand::SetMenToBlazonConversionMode { on: true },
    )];

    let mut legacy_display = super::super::HostDisplayState::default();
    let mut legacy_input = InputState::default();
    let mut legacy_dev = DevState::default();
    legacy.apply_commands(&mut legacy_display, &mut legacy_input, &assets, &commands);
    let legacy_events = legacy.perform_hourglass(
        &mut legacy_display,
        &mut legacy_input,
        &assets,
        &mut legacy_dev,
    );
    let legacy_hash = crate::replay::state_hash(&legacy);

    let output = framed
        .advance_frame(&assets, SimulationFrameInput::from_player_inputs(commands))
        .expect("advance frame");

    assert_eq!(output.frame_before, 0);
    assert_eq!(output.frame_after, 1);
    assert_eq!(output.state_hash, legacy_hash);
    assert_eq!(crate::replay::state_hash(&framed), legacy_hash);
    assert_eq!(
        serde_json::to_value(&output.events).expect("serialize frame events"),
        serde_json::to_value(&legacy_events).expect("serialize legacy side effects"),
    );
    assert_eq!(
        output.events.pending_minimap_position, legacy_events.pending_minimap_position,
        "this host-local effect is serde-skipped and must be compared explicitly"
    );
    assert!(framed.is_men_to_blazon_conversion_mode());
}

#[test]
fn unhashed_transactions_preserve_state_and_all_serialized_outputs() {
    let (mut hashed, assets) = frame_api_fixture();
    let mut unhashed = hashed.clone();
    let inputs = [
        SimulationFrameInput::from_player_inputs(vec![PlayerInput::host(
            PlayerCommand::SetMenToBlazonConversionMode { on: true },
        )]),
        SimulationFrameInput::no_hourglass().with_post_initialize(true),
        SimulationFrameInput::no_hourglass().with_post_commands(vec![SimCommand::host(
            PlayerCommand::SetMenToBlazonConversionMode { on: false },
        )]),
        SimulationFrameInput::default(),
    ];
    for input in inputs {
        let expected = hashed.advance_frame(&assets, input.clone()).unwrap();
        let actual = unhashed.advance_frame_without_hash(&assets, input).unwrap();
        assert_eq!(expected.state_hash, crate::replay::state_hash(&hashed));
        assert_eq!(expected.state_hash, crate::replay::state_hash(&unhashed));
        let mut expected = serde_json::to_value(expected).unwrap();
        let mut actual = serde_json::to_value(actual).unwrap();
        expected.as_object_mut().unwrap().remove("state_hash");
        actual.as_object_mut().unwrap().remove("state_hash");
        assert_eq!(actual, expected);
    }
}

#[test]
fn recorded_drop_ale_facts_round_trip_and_reject_atomically() {
    let (mut engine, assets) = frame_api_fixture();
    let owner = EntityId::Pc(crate::entity_id::PcId(36));
    let destination = crate::coordinates::MapPoint::new(778.0, 1714.0);
    let fallback_sector =
        crate::position_interface::SectorHandle::new(25).expect("fallback sector is valid");
    engine.inner.t_launch_element(
        &assets,
        pending_drop_ale_seek(owner, destination, fallback_sector),
    );

    let fact = recorded_drop_ale_fact(owner, destination);
    let input = SimulationFrameInput::no_hourglass().with_external_facts(
        ExternalFacts::default().with_recorded_drop_ale_routes(vec![fact.clone()]),
    );
    let encoded = bitcode::encode(&input);
    let decoded: SimulationFrameInput = bitcode::decode(&encoded).expect("decode typed frame fact");
    let mut direct = engine.clone();
    let mut replayed = engine.clone();
    direct
        .advance_frame(&assets, input)
        .expect("admit recorded DropAle route");
    replayed
        .advance_frame(&assets, decoded)
        .expect("replay recorded DropAle route");
    assert_eq!(
        crate::replay::state_hash(&direct),
        crate::replay::state_hash(&replayed),
        "the full frame journal must retain delayed route resolution"
    );

    let before = crate::replay::state_hash(&engine);
    let rejected = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default().with_recorded_drop_ale_routes(vec![
                    fact,
                    recorded_drop_ale_fact(EntityId::Pc(crate::entity_id::PcId(37)), destination),
                ]),
            ),
        )
        .expect_err("a route without a pending DropAle seek must be rejected");
    assert!(matches!(
        rejected,
        FrameAdvanceError::RecordedDropAleRouteRejected { index: 1, .. }
    ));
    assert_eq!(
        crate::replay::state_hash(&engine),
        before,
        "a rejected later fact must not publish the accepted prefix"
    );
}

#[test]
fn paused_campaign_actions_are_typed_no_hourglass_transactions() {
    let (mut engine, assets) = frame_api_fixture();
    engine
        .inner
        .mission_domain
        .campaign
        .last_pseudo_mission_status = crate::mission::MissionStatus::Won;
    let blazons_before = engine
        .campaign()
        .get_value(crate::campaign::CampaignValue::Blazon);

    let output = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_external_actions(vec![
                ExternalAction::CampaignBuyBlazon { mission_index: 0 },
                ExternalAction::AcknowledgePseudoMissionDebrief,
            ]),
        )
        .expect("admit paused campaign actions");

    assert!(!output.hourglass_ran);
    assert_eq!(output.frame_before, output.frame_after);
    assert!(matches!(
        output.external_action_results.as_slice(),
        [
            ExternalActionResult::CampaignBuyBlazon {
                closed_by_cascade: false
            },
            ExternalActionResult::AcknowledgePseudoMissionDebrief
        ]
    ));
    assert_eq!(
        engine
            .campaign()
            .get_value(crate::campaign::CampaignValue::Blazon),
        blazons_before + 1
    );
    assert_eq!(
        engine.campaign().get_last_pseudo_mission_status(),
        crate::mission::MissionStatus::Available
    );
}

#[test]
fn frame_api_applies_sound_external_fact_at_pre_hourglass_boundary() {
    use crate::sound::{ExclamationGroup, PendingExclamation, ResolvedExclamation};

    let (mut framed, assets) = frame_api_fixture();
    let profile_id = 0x4651_0000;
    framed
        .inner
        .feedback
        .sound_sim
        .pending_exclamations
        .push(PendingExclamation {
            actor_id: 191,
            group: ExclamationGroup::Civilian,
            profile_id,
            exclamation_id: 62,
            variant: -1,
        });
    let resolution = ResolvedExclamation {
        actor_id: 191,
        identifier: profile_id | 62,
        exclamation_id: 62,
        duration_frames: 24,
    };

    framed
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![SimCommand::from(PlayerCommand::Noop)])
                .with_external_facts(
                    ExternalFacts::default()
                        .with_sound_boundary(SoundBoundary::live(vec![resolution])),
                ),
        )
        .expect("advance frame with sound fact");

    assert!(framed.sound_sim().resolved_exclamations.is_empty());
    assert_eq!(framed.sound_sim().playing_exclamations.len(), 1);
    assert_eq!(framed.sound_sim().playing_exclamations[0].actor_id, 191);
    assert_eq!(
        framed.sound_sim().playing_exclamations[0].finish_frame,
        24,
        "the fact is resolved at the frame-0 boundary before the hourglass increments the clock"
    );
}

fn ranked_execution() -> crate::ranked_resim::RankedExecutionContext {
    crate::ranked_resim::RankedExecutionContext::new(
        crate::engine::RankedSimulationPolicy::standard_medium(),
    )
}

fn ranked_sound_boundary_fixture(variant: i32) -> (Engine, LevelAssets) {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::sound::{ExclamationGroup, PendingExclamation};

    let (mut engine, mut assets) = frame_api_fixture();
    let policy = crate::engine::RankedSimulationPolicy::standard_medium();
    let config = policy.expected_config();
    engine.inner.control.sim_config = config;
    engine.inner.control.mission_start_sim_config = config;

    let profile_id = 0x4651_0000;
    let exclamation_id = 62;
    engine
        .inner
        .feedback
        .sound_sim
        .pending_exclamations
        .push(PendingExclamation {
            actor_id: 191,
            group: ExclamationGroup::Civilian,
            profile_id,
            exclamation_id,
            variant,
        });
    assets.audio.speech_timing_catalog = Arc::new(crate::engine::SpeechTimingCatalog {
        groups: BTreeMap::from([(
            profile_id | u32::from(exclamation_id),
            crate::engine::SpeechTimingGroup {
                gaps: 1,
                variants: vec![
                    crate::engine::SpeechTimingVariant {
                        sample_identity: "speech-a.wav".into(),
                        duration_frames: Some(17),
                    },
                    crate::engine::SpeechTimingVariant {
                        sample_identity: "speech-b.wav".into(),
                        duration_frames: Some(29),
                    },
                ],
            },
        )]),
    });
    (engine, assets)
}

fn ranked_sound_resolution(duration_frames: u32) -> crate::sound::ResolvedExclamation {
    crate::sound::ResolvedExclamation {
        actor_id: 191,
        identifier: 0x4651_003e,
        exclamation_id: 62,
        duration_frames,
    }
}

#[test]
fn verifier_context_enforces_rules_after_save_load_and_compressed_restore() {
    let (engine, assets) = ranked_sound_boundary_fixture(-1);
    let execution = ranked_execution();
    let persisted = engine.capture_persisted_state().unwrap();
    let loaded = Engine::restore_from_snapshot(
        &mut crate::engine::HostDisplayState::default(),
        Engine::from_persisted_state(persisted),
        &assets,
    )
    .unwrap();
    let compressed = crate::engine::CompressedEngineSnapshot::capture(&engine).unwrap();
    for mut restored in [loaded, compressed.restore(&assets).unwrap()] {
        let before = crate::replay::state_hash(&restored);
        let setting =
            SimulationFrameInput::no_hourglass().with_post_commands(vec![SimCommand::host(
                PlayerCommand::SetTimedMissionsEnabled { enabled: true },
            )]);
        assert!(matches!(
            execution.advance_frame(&mut restored, &assets, setting),
            Err(FrameAdvanceError::RankedSimulationSettingCommandRejected { .. })
        ));
        let sound = SimulationFrameInput::no_hourglass().with_external_facts(
            ExternalFacts::default().with_sound_boundary(SoundBoundary::replay(vec![])),
        );
        assert!(matches!(
            execution.advance_frame(&mut restored, &assets, sound),
            Err(FrameAdvanceError::SoundBoundaryRejected { .. })
        ));
        assert_eq!(crate::replay::state_hash(&restored), before);

        // The same engine can run locally without inheriting verifier rules.
        restored
            .advance_frame(
                &assets,
                SimulationFrameInput::no_hourglass().with_post_commands(vec![SimCommand::host(
                    PlayerCommand::SetTimedMissionsEnabled { enabled: false },
                )]),
            )
            .unwrap();
        assert!(matches!(
            execution.advance_frame(&mut restored, &assets, SimulationFrameInput::no_hourglass()),
            Err(FrameAdvanceError::RankedSimulationConfigViolation { .. })
        ));
    }
}

#[test]
fn ranked_sound_boundary_accepts_only_sealed_authored_timing() {
    let (mut random_engine, random_assets) = ranked_sound_boundary_fixture(-1);
    ranked_execution()
        .advance_frame(
            &mut random_engine,
            &random_assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default()
                    .with_sound_boundary(SoundBoundary::live(vec![ranked_sound_resolution(29)])),
            ),
        )
        .expect("random playback uses the canonical maximum English duration");

    let (mut explicit_engine, explicit_assets) = ranked_sound_boundary_fixture(0);
    ranked_execution()
        .advance_frame(
            &mut explicit_engine,
            &explicit_assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default()
                    .with_sound_boundary(SoundBoundary::live(vec![ranked_sound_resolution(17)])),
            ),
        )
        .expect("an explicit speech choice must use its ordered sealed variant");
}

#[test]
fn ranked_sound_boundary_rejects_forged_duration_and_variant() {
    for (variant, duration, expected_reason) in [
        (-1, 23, "unauthoritative duration"),
        (-1, 17, "unauthoritative duration"),
        (0, 29, "unauthoritative duration"),
        (2, 17, "outside the 2 authored variants"),
        (-2, 17, "invalid variant -2"),
    ] {
        let (mut engine, assets) = ranked_sound_boundary_fixture(variant);
        let before = crate::replay::state_hash(&engine);
        let error = ranked_execution()
            .advance_frame(
                &mut engine,
                &assets,
                SimulationFrameInput::no_hourglass().with_external_facts(
                    ExternalFacts::default().with_sound_boundary(SoundBoundary::live(vec![
                        ranked_sound_resolution(duration),
                    ])),
                ),
            )
            .expect_err("forged ranked speech timing must fail closed");
        let FrameAdvanceError::SoundBoundaryRejected { reason, .. } = error else {
            panic!("unexpected ranked sound error: {error:?}");
        };
        assert!(
            reason.contains(expected_reason),
            "unexpected rejection for variant {variant}: {reason}"
        );
        assert_eq!(crate::replay::state_hash(&engine), before);
    }
}

#[test]
fn ranked_sound_boundary_rejects_replay_policy() {
    let (mut engine, assets) = ranked_sound_boundary_fixture(-1);
    let before = crate::replay::state_hash(&engine);
    let error = ranked_execution()
        .advance_frame(
            &mut engine,
            &assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default()
                    .with_sound_boundary(SoundBoundary::replay(vec![ranked_sound_resolution(17)])),
            ),
        )
        .expect_err("ranked runs must reject Original-trace sound authority");
    assert!(matches!(
        error,
        FrameAdvanceError::SoundBoundaryRejected {
            policy: SoundBoundaryPolicy::Replay,
            ..
        }
    ));
    assert_eq!(crate::replay::state_hash(&engine), before);
}

#[test]
fn rejected_live_sound_boundary_is_atomic() {
    use crate::sound::{ExclamationGroup, PendingExclamation, ResolvedExclamation};

    let (mut engine, assets) = frame_api_fixture();
    engine
        .inner
        .feedback
        .sound_sim
        .pending_exclamations
        .push(PendingExclamation {
            actor_id: 191,
            group: ExclamationGroup::Civilian,
            profile_id: 0x4651_0000,
            exclamation_id: 62,
            variant: -1,
        });
    let invalid_resolution = ResolvedExclamation {
        actor_id: 192,
        identifier: 0x4651_003f,
        exclamation_id: 63,
        duration_frames: 24,
    };
    let engine_hash_before = crate::replay::state_hash(&engine);
    let error = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![SimCommand::from(
                PlayerCommand::SetMenToBlazonConversionMode { on: true },
            )])
            .with_external_facts(
                ExternalFacts::default()
                    .with_sound_boundary(SoundBoundary::live(vec![invalid_resolution])),
            ),
        )
        .expect_err("a live sound resolution must match the pending FIFO");

    assert!(matches!(
        error,
        FrameAdvanceError::SoundBoundaryRejected {
            policy: SoundBoundaryPolicy::Live,
            ..
        }
    ));
    assert_eq!(crate::replay::state_hash(&engine), engine_hash_before);
    assert_eq!(engine.frame_counter(), 0);
    assert!(!engine.is_men_to_blazon_conversion_mode());
}

#[test]
fn rejected_external_fact_prevents_command_and_hourglass() {
    use crate::element::Command;
    use crate::sequence::{Field, FieldValue, Sequence, SequenceElement};

    let (mut engine, assets) = frame_api_fixture();
    engine.set_external_director_completion_replay(true);

    // Launch a real camera command. The first completion therefore mutates
    // the Engine before the second, invalid completion is rejected.
    let mut camera = SequenceElement::new_generic(1, Command::CameraGoto, None);
    camera.set_property(
        Field::CameraPoint,
        FieldValue::GeoPoint2D { x: 100.0, y: 100.0 },
    );
    camera.set_property(Field::CameraSpeed, FieldValue::Integer(0));
    let mut sequence = Sequence::new();
    sequence.append_element(camera);
    let sequence_id = engine
        .inner
        .orders
        .sequence_manager
        .insert_sequence(sequence);
    engine
        .inner
        .orders
        .sequence_manager
        .start_sequence_level(sequence_id);
    engine.inner.t_element_in_progress(&assets, sequence_id, 0);
    engine.inner.feedback.cutscene_camera.sequence_element =
        Some(crate::sequence::SequenceElementRef::new(sequence_id, 0));
    assert!(
        engine
            .inner
            .feedback
            .cutscene_camera
            .sequence_element
            .is_some(),
        "fixture must have an active CameraGoto"
    );

    let engine_hash_before = crate::replay::state_hash(&engine);
    let mut accepted_engine = engine.clone();
    accepted_engine
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default()
                    .with_director_completions(vec![DirectorCompletion::CameraGoto]),
            ),
        )
        .expect("the first director fact must be independently valid");
    assert_ne!(
        crate::replay::state_hash(&accepted_engine),
        engine_hash_before,
        "the accepted prefix must mutate the staged engine"
    );
    let error = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![
                SimCommand::from(PlayerCommand::SetMenToBlazonConversionMode { on: true }),
                SimCommand::from(PlayerCommand::MouseRightUp),
            ])
            .with_external_facts(ExternalFacts::default().with_director_completions(
                vec![
                    DirectorCompletion::CameraGoto,
                    DirectorCompletion::CameraGoto,
                ],
            )),
        )
        .expect_err("the second completion has no active camera command");

    assert!(matches!(
        error,
        FrameAdvanceError::DirectorCompletionRejected {
            index: 1,
            completion: DirectorCompletion::CameraGoto,
            ..
        }
    ));
    assert_eq!(crate::replay::state_hash(&engine), engine_hash_before);
    assert_eq!(engine.frame_counter(), 0);
    assert!(!engine.is_men_to_blazon_conversion_mode());
}

#[test]
fn no_hourglass_director_prefix_exposes_new_delayed_drop_ale_seek() {
    use crate::element::Command;
    use crate::sequence::{Field, FieldValue, Sequence, SequenceElement};

    let (mut engine, assets) = frame_api_fixture();
    engine.set_external_director_completion_replay(true);
    let owner = EntityId::Pc(crate::entity_id::PcId(36));
    let destination = crate::coordinates::MapPoint::new(778.0, 1714.0);
    let fallback_sector =
        crate::position_interface::SectorHandle::new(25).expect("valid fallback sector");

    let mut camera = SequenceElement::new_generic(1, Command::CameraGoto, None);
    camera.set_property(
        Field::CameraPoint,
        FieldValue::GeoPoint2D { x: 100.0, y: 100.0 },
    );
    camera.set_property(Field::CameraSpeed, FieldValue::Integer(0));
    let mut seek = pending_drop_ale_seek(owner, destination, fallback_sector);
    seek.command_level = 2;
    let mut sequence = Sequence::new();
    sequence.append_element(camera);
    sequence.append_element(seek);
    let sequence_id = engine
        .inner
        .orders
        .sequence_manager
        .insert_sequence(sequence);
    engine
        .inner
        .orders
        .sequence_manager
        .start_sequence_level(sequence_id);
    engine.inner.t_element_in_progress(&assets, sequence_id, 0);
    engine.inner.feedback.cutscene_camera.sequence_element =
        Some(crate::sequence::SequenceElementRef::new(sequence_id, 0));

    assert!(
        !engine.has_pending_recorded_drop_ale_route(owner, destination),
        "the later command level must not be claimable before the prefix releases it"
    );
    engine
        .advance_frame(
            &assets,
            SimulationFrameInput::no_hourglass().with_external_facts(
                ExternalFacts::default()
                    .with_director_completions(vec![DirectorCompletion::CameraGoto]),
            ),
        )
        .expect("stage director prefix");
    assert!(
        engine.has_pending_recorded_drop_ale_route(owner, destination),
        "the delayed route collector must inspect state after the director/sound prefix"
    );
}

#[test]
fn external_facts_are_part_of_the_authoritative_frame_journal() {
    use crate::sound::{ExclamationGroup, PendingExclamation, ResolvedExclamation};

    let (mut initial, assets) = frame_api_fixture();
    let profile_id = 0x4651_0000;
    initial
        .inner
        .feedback
        .sound_sim
        .pending_exclamations
        .push(PendingExclamation {
            actor_id: 191,
            group: ExclamationGroup::Civilian,
            profile_id,
            exclamation_id: 62,
            variant: -1,
        });
    let mut complete_journal = initial.clone();
    let mut command_only_journal = initial;
    let command = SimCommand::from(PlayerCommand::Noop);
    let resolution = ResolvedExclamation {
        actor_id: 191,
        identifier: profile_id | 62,
        exclamation_id: 62,
        duration_frames: 24,
    };

    let complete_output = complete_journal
        .advance_frame(
            &assets,
            SimulationFrameInput::new(vec![command.clone()]).with_external_facts(
                ExternalFacts::default().with_sound_boundary(SoundBoundary::live(vec![resolution])),
            ),
        )
        .expect("advance complete frame journal");

    let command_only_output = command_only_journal
        .advance_frame(&assets, SimulationFrameInput::new(vec![command]))
        .expect("advance command-only frame journal");

    assert_ne!(
        complete_output.state_hash, command_only_output.state_hash,
        "replaying commands without the recorded host sound fact must not be treated as equivalent"
    );
    assert_eq!(complete_journal.sound_sim().playing_exclamations.len(), 1);
    assert!(complete_journal.sound_sim().pending_exclamations.is_empty());
    assert!(
        command_only_journal
            .sound_sim()
            .playing_exclamations
            .is_empty()
    );
    assert_eq!(
        command_only_journal.sound_sim().pending_exclamations.len(),
        1
    );
}

#[test]
fn closed_body_gate_is_not_a_paused_presentation_boundary() {
    let (mut engine, assets) = frame_api_fixture();
    let output = engine
        .advance_frame(
            &assets,
            SimulationFrameInput::default().with_simulation_body_allowed(false),
        )
        .expect("advance with only the actor/world body gated");

    assert_eq!(output.frame_before, 0);
    assert_eq!(output.frame_after, 1);
    assert_eq!(engine.frame_counter(), 1);
}

fn parity_position_sprite(state: &serde_json::Value) -> (u32, u32) {
    (
        state["position"]["sprite"]["x"]["bits"]
            .as_u64()
            .expect("sprite x bits") as u32,
        state["position"]["sprite"]["y"]["bits"]
            .as_u64()
            .expect("sprite y bits") as u32,
    )
}

#[test]
fn parity_runtime_projects_current_sprite_top_left_for_ordinary_entities() {
    let mut inner = EngineInner::new();
    let mut element = {
        let mut initial_element = crate::element::ElementData::default();
        initial_element.kind = crate::element::ElementKind::Fx;
        initial_element
    };
    element.sprite.center = crate::coordinates::SpriteAnchor::new(150.0, 150.0);
    element
        .sprite
        .position_iface
        .set_cached_sprite_position(crate::coordinates::MapPoint::new(1688.0, 150.0));
    element.set_position_map(crate::coordinates::MapPoint::new(1836.2246, 301.3214));
    let id = inner.add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
        element,
        fx: Default::default(),
    }));

    let state = Engine {
        inner,
        bootstrap_open: false,
    }
    .parity_entity_runtime_state(id, &LevelAssets::new());

    assert_eq!(
        parity_position_sprite(&state),
        (1686.0_f32.to_bits(), 151.0_f32.to_bits())
    );
}

#[test]
fn parity_runtime_preserves_target_cached_sprite_anchor() {
    let mut inner = EngineInner::new();
    let mut element = {
        let mut initial_element = crate::element::ElementData::default();
        initial_element.kind = crate::element::ElementKind::Target;
        initial_element
    };
    element.sprite.center = crate::coordinates::SpriteAnchor::new(30.0, 140.0);
    element
        .sprite
        .position_iface
        .set_cached_sprite_position(crate::coordinates::MapPoint::new(2791.0, 171.0));
    element.set_position_map_preserving_3d(crate::coordinates::MapPoint::new(2823.0, 312.0));
    let id = inner.add_test_entity(crate::element::Entity::Target(
        crate::element::ElementTarget {
            element,
            fx: Default::default(),
            target: Default::default(),
        },
    ));

    let state = Engine {
        inner,
        bootstrap_open: false,
    }
    .parity_entity_runtime_state(id, &LevelAssets::new());

    assert_eq!(
        parity_position_sprite(&state),
        (2791.0_f32.to_bits(), 171.0_f32.to_bits())
    );
}

#[test]
fn parity_runtime_refreshes_bank_dimensions_only_after_recorded_boundary() {
    struct Frames;
    impl crate::engine::PixelOpacityLookup for Frames {
        fn sprite_dimensions(&self, bank_id: u32) -> Option<(u16, u16)> {
            (bank_id == 73).then_some((48, 19))
        }

        fn is_pixel_opaque(
            &self,
            _bank_id: u32,
            _x: u16,
            _y: u16,
            _blue_pixels_are_in: bool,
        ) -> bool {
            false
        }
    }

    let mut inner = EngineInner::new();
    let mut sprite = crate::sprite::Sprite {
        current_width: 44,
        current_height: 20,
        current_row: 0,
        current_frame: 1,
        masked: true,
        ..Default::default()
    };
    // The stale 44-pixel cache ends before the viewport, while the
    // current 48-pixel bank surface intersects it. The original game's visibility test
    // uses the latter before target-sprite creation publishes the cache.
    sprite
        .position_iface
        .set_map_position(crate::coordinates::MapPoint::new(-47.0, 0.0));
    sprite.scripts = std::sync::Arc::new(vec![crate::sprite_script::SpriteScript {
        frame_ids: vec![72, 73],
        offsets: vec![
            crate::coordinates::SpriteFrameOffset::ZERO,
            crate::coordinates::SpriteFrameOffset::ZERO,
        ],
        ..Default::default()
    }]);
    let id = inner.add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
        element: {
            let mut initial_element = crate::element::ElementData::default();
            initial_element.kind = crate::element::ElementKind::Fx;
            initial_element.active = true;
            initial_element.sprite = sprite;
            initial_element
        },
        fx: Default::default(),
    }));
    let assets = LevelAssets {
        attachments: crate::engine::LevelRuntimeAttachments {
            pixel_opacity: Some(std::sync::Arc::new(Frames)),
            ..Default::default()
        },
        ..LevelAssets::new()
    };

    let mut engine = Engine {
        inner,
        bootstrap_open: false,
    };
    let before_refresh = engine.parity_entity_runtime_state(id, &assets);
    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, false);
    let after_refresh = engine.parity_entity_runtime_state(id, &assets);

    assert_eq!(before_refresh["sprite"]["width"], 44);
    assert_eq!(before_refresh["sprite"]["height"], 20);
    assert_eq!(before_refresh["sprite"]["masked"], true);
    assert_eq!(after_refresh["sprite"]["width"], 48);
    assert_eq!(after_refresh["sprite"]["height"], 19);
    assert_eq!(after_refresh["sprite"]["masked"], false);
}

#[test]
fn missing_draw_view_skips_presentation_cache_refresh() {
    struct Frames;
    impl crate::engine::PixelOpacityLookup for Frames {
        fn sprite_dimensions(&self, bank_id: u32) -> Option<(u16, u16)> {
            (bank_id == 73).then_some((24, 55))
        }

        fn is_pixel_opaque(
            &self,
            _bank_id: u32,
            _x: u16,
            _y: u16,
            _blue_pixels_are_in: bool,
        ) -> bool {
            false
        }
    }

    let mut inner = EngineInner::new();
    let mut sprite = crate::sprite::Sprite {
        current_width: 20,
        current_height: 53,
        current_row: 0,
        current_frame: 0,
        ..Default::default()
    };
    // The reconstructed view ends at x=1024. Original passes that exact
    // box to sprite visibility; DrawManager's separate +/-1 draw range
    // must not leak into the element refresh visibility test.
    sprite.center = crate::coordinates::SpriteAnchor::new(-1025.0, -20.0);
    sprite.scripts = std::sync::Arc::new(vec![crate::sprite_script::SpriteScript {
        frame_ids: vec![73],
        offsets: vec![crate::coordinates::SpriteFrameOffset::ZERO],
        ..Default::default()
    }]);
    let id = inner.add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
        element: {
            let mut initial_element = crate::element::ElementData::default();
            initial_element.kind = crate::element::ElementKind::Fx;
            initial_element.active = true;
            initial_element.sprite = sprite;
            initial_element
        },
        fx: Default::default(),
    }));
    let assets = LevelAssets {
        attachments: crate::engine::LevelRuntimeAttachments {
            pixel_opacity: Some(std::sync::Arc::new(Frames)),
            ..Default::default()
        },
        ..LevelAssets::new()
    };
    let mut engine = Engine {
        inner,
        bootstrap_open: false,
    };
    let gameplay_position = engine.inner.world.entities[id]
        .as_ref()
        .expect("test entity must remain occupied")
        .element_data()
        .position_map();

    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, false);
    let without_legacy_edge = engine.parity_entity_runtime_state(id, &assets);
    assert_eq!(without_legacy_edge["sprite"]["width"], 20);
    assert_eq!(without_legacy_edge["sprite"]["height"], 53);

    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, true);
    let with_legacy_edge = engine.parity_entity_runtime_state(id, &assets);
    assert_eq!(with_legacy_edge["sprite"]["width"], 20);
    assert_eq!(with_legacy_edge["sprite"]["height"], 53);
    assert_eq!(
        engine.inner.world.entities[id]
            .as_ref()
            .expect("test entity must remain occupied")
            .element_data()
            .position_map(),
        gameplay_position,
        "presentation compatibility must not mutate gameplay position"
    );

    let sprite = engine.inner.world.entities[id]
        .as_mut()
        .expect("test entity must remain occupied")
        .sprite_mut();
    sprite.current_width = 20;
    sprite.current_height = 53;
    sprite.center = crate::coordinates::SpriteAnchor::new(-1024.0, -20.0);
    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, true);
    let touching_view_edge = engine.parity_entity_runtime_state(id, &assets);
    assert_eq!(touching_view_edge["sprite"]["width"], 20);
    assert_eq!(touching_view_edge["sprite"]["height"], 53);

    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, false);
    let with_exact_view = engine.parity_entity_runtime_state(id, &assets);
    assert_eq!(with_exact_view["sprite"]["width"], 24);
    assert_eq!(with_exact_view["sprite"]["height"], 55);

    // Original also leaves an off-screen sprite's cached dimensions
    // untouched when its current frame ends one unit above the viewport
    // (interactive session 003, session 0003, frame 780).
    let sprite = engine.inner.world.entities[id]
        .as_mut()
        .expect("test entity must remain occupied")
        .sprite_mut();
    sprite.current_width = 20;
    sprite.current_height = 53;
    sprite.center = crate::coordinates::SpriteAnchor::new(0.0, 56.0);
    engine
        .parity_replay_setup()
        .refresh_sprite_dimension_cache(&assets, true);
    let above_legacy_near_edge = engine.parity_entity_runtime_state(id, &assets);
    assert_eq!(above_legacy_near_edge["sprite"]["width"], 20);
    assert_eq!(above_legacy_near_edge["sprite"]["height"], 53);
}

#[test]
fn parity_runtime_projection_ordinal_includes_original_default_ground_slot() {
    use crate::sight_obstacle::{SIGHTOBSTACLE_PROJECTION_AREA, SightObstacle};

    let mut assets = LevelAssets::new();
    assets.environment.static_sight_obstacles = std::sync::Arc::new(vec![
        SightObstacle::new_default(10),
        SightObstacle::new(11, SIGHTOBSTACLE_PROJECTION_AREA),
        SightObstacle::new_default(12),
        SightObstacle::new(13, SIGHTOBSTACLE_PROJECTION_AREA),
    ]);

    for (handle, expected_ordinal) in [(1_u32, 1_u64), (3, 2)] {
        let mut inner = EngineInner::new();
        let mut element = {
            let mut initial_element = crate::element::ElementData::default();
            initial_element.kind = crate::element::ElementKind::Fx;
            initial_element
        };
        element.set_layer(0);
        element.set_obstacle_index(
            crate::position_interface::ObstacleHandle::new(handle),
            Some(crate::position_interface::PlaneZCoeffs {
                az: 0.0,
                bz: 0.0,
                dz: 0.0,
            }),
        );
        let id = inner.add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
            element,
            fx: Default::default(),
        }));

        let state = Engine {
            inner,
            bootstrap_open: false,
        }
        .parity_entity_runtime_state(id, &assets);
        assert_eq!(
            state["position"]["obstacle"],
            serde_json::json!({ "kind": "projection", "index": expected_ordinal })
        );
    }
}

#[test]
fn parity_game_ui_state_preserves_serialized_latches() {
    let mut inner = EngineInner::new();
    let ui = &mut inner.script_domains.mission_ui;
    ui.campaign_map = true;
    ui.campaign_map_displayed = true;
    ui.game_post_initialized = true;
    ui.start_mission_disabled_temp = true;
    ui.quit_mission_disabled_temp = false;
    ui.start_mission_enabled = true;
    ui.quit_mission_enabled = false;

    assert_eq!(
        Engine {
            inner,
            bootstrap_open: false
        }
        .parity_game_ui_state(),
        serde_json::json!({
            "campaign_map": true,
            "campaign_map_displayed": true,
            "post_initialized": true,
            "start_mission_disabled_temp": true,
            "quit_mission_disabled_temp": false,
            "start_mission_enabled": true,
            "quit_mission_enabled": false,
        })
    );
}

#[test]
fn diagnostic_snapshot_omits_only_nonserializable_original_rng_replay() {
    let mut inner = EngineInner::new();
    inner.control.rng = SimulationRng::with_original_replay(vec![11, 22]);
    let engine = Engine {
        inner,
        bootstrap_open: false,
    };

    assert!(serde_json::to_value(&engine).is_err());
    let diagnostic = engine.diagnostic_snapshot_without_original_rng_replay();

    assert_eq!(engine.original_rng_replay_cursor(), Some(0));
    assert_eq!(diagnostic.original_rng_replay_cursor(), None);
    serde_json::to_value(&diagnostic).expect("diagnostic engine must serialize");
}

#[test]
fn legacy_additional_arrow_refreshes_advance_real_sprite_state() {
    let mut inner = EngineInner::new();
    inner.control.rng = SimulationRng::with_original_replay(vec![11, 22, 33, 44]);
    inner.control.arrow_refresh_pending = true;
    let projectile = crate::element::ElementProjectile {
        element: {
            let mut initial_element = crate::element::ElementData::default();
            initial_element.kind = crate::element::ElementKind::ObjectProjectile;
            initial_element.active = true;
            initial_element
        },
        object: crate::element::ObjectData {
            object_type: crate::element::ObjectType::Arrow,
            ..Default::default()
        },
        projectile: crate::element::ProjectileData {
            falling: true,
            falling_direction: 8,
            trajectory: vec![crate::element::TrajectoryPoint {
                position: crate::coordinates::WorldPoint3D::new(1.0, 0.0, 0.0),
                time: 1,
            }],
            ..Default::default()
        },
    };
    let id = inner.add_test_entity(crate::element::Entity::Projectile(projectile));
    let mut engine = Engine {
        inner,
        bootstrap_open: false,
    };

    assert_eq!(
        engine
            .parity_replay_setup()
            .pending_falling_arrow_refresh_draw_count(),
        1
    );
    engine
        .parity_replay_setup()
        .replay_legacy_additional_arrow_refreshes(3);

    assert_eq!(engine.original_rng_replay_cursor(), Some(3));
    assert!(engine.inner.control.arrow_refresh_pending);
    let crate::element::Entity::Projectile(arrow) = engine.ent(id) else {
        panic!("test arrow changed entity kind");
    };
    assert_eq!(arrow.projectile.falling_direction, 2);
    assert_eq!(arrow.element.sprite.current_row, 4);
    assert!((3..=5).contains(&arrow.element.sprite.current_frame));
}

#[test]
fn campaign_selection_transfers_one_rng_sequence_to_mission_construction() {
    let mut profiles = crate::profiles::ProfileManager::default();
    profiles.missions.push(crate::profiles::MissionProfile {
        id: 0,
        location: crate::profiles::MissionLocation::Sherwood,
        life_time: 100,
        max_ransom: 200_000,
        max_gang_size: u16::MAX,
        ..Default::default()
    });
    for id in 1..=2 {
        profiles.missions.push(crate::profiles::MissionProfile {
            id,
            mission_type: crate::profiles::MissionType::Rescue,
            location: crate::profiles::MissionLocation::York,
            life_time: 100,
            access_probability: 50,
            max_ransom: 200_000,
            max_gang_size: u16::MAX,
            ..Default::default()
        });
    }

    let mut campaign = Campaign::default();
    for profile_idx in 0..3 {
        campaign.missions.push(crate::mission::Mission {
            profile_idx: Some(profile_idx),
            ..Default::default()
        });
    }
    campaign.accessible_mission_indices = vec![1, 2];

    let seed = 0xCA11_AB1E;
    let config = SimConfig::default();
    let reference_context = crate::sim_rng::SimulationContext::with_seed_and_config(seed, config);
    let mut reference_campaign = campaign.clone();
    let expected_mission = reference_campaign.determine_next_mission(&reference_context, &profiles);
    let expected_next_seed = reference_context.seed();
    let expected_next_draw = crate::sim_rng::u32(
        &reference_context,
        crate::sim_rng::RngSite::TitbitUpdate,
        ..,
    );

    let (_campaign, mission, next_seed, next_config) =
        Engine::select_next_mission(campaign, &profiles, seed, config);
    let mission_context =
        crate::sim_rng::SimulationContext::with_seed_and_config(next_seed, config);
    let actual_next_draw =
        crate::sim_rng::u32(&mission_context, crate::sim_rng::RngSite::TitbitUpdate, ..);

    assert_eq!(mission, expected_mission);
    assert_eq!(next_seed, expected_next_seed);
    assert_eq!(next_config, config);
    assert_eq!(actual_next_draw, expected_next_draw);
}

fn scripted_snapshot_fixture() -> (
    Engine,
    LevelAssets,
    std::sync::Arc<crate::script_manager::ScriptProgram>,
    crate::sequence::SequenceId,
) {
    let scb = crate::scb::ScbFile {
        version: crate::scb::SCB_VERSION,
        classes: vec![crate::engine::test_support::asm::empty_startup_class(
            "snapshot_attachment_test.scs".to_owned(),
        )],
    };
    let program = std::sync::Arc::new(
        crate::script_manager::ScriptProgram::from_scb(scb).expect("prepare test bytecode"),
    );
    let script_name = "snapshot_attachment_test".to_owned();
    let script = crate::engine::MissionScript::from_program(script_name.clone(), program.clone())
        .expect("minimal StartUp script");

    let mut assets = LevelAssets::new();
    assets.scripts.mission_name = Some(script_name.clone());
    std::sync::Arc::make_mut(&mut assets.scripts.mission_programs)
        .insert(script_name, program.clone());

    let mut inner = EngineInner::new();
    inner.scripts.install_mission(script);
    inner.scripts.attach_native_capabilities(&assets);
    let mut sequence = crate::sequence::Sequence::new();
    sequence.append_element(crate::sequence::SequenceElement::new(
        1,
        crate::element::Command::Generic,
        None,
    ));
    let sequence_id = inner.t_launch_sequence(&assets, sequence);

    (
        Engine {
            inner,
            bootstrap_open: false,
        },
        assets,
        program,
        sequence_id,
    )
}

fn decoded_engine(engine: &Engine) -> Engine {
    serde_json::from_str(&serde_json::to_string(engine).expect("serialize engine snapshot"))
        .expect("decode engine snapshot")
}

#[test]
fn persisted_capture_rejects_nonfinite_state_and_original_parity_rng() {
    let (mut source, _, _, _) = scripted_snapshot_fixture();
    source.inner.feedback.cutscene_camera.zoom_factor = f32::NAN;
    assert!(source.capture_persisted_state().is_err());
    let serialized = serde_json::to_vec(&source).unwrap();
    assert!(serde_json::from_slice::<Engine>(&serialized).is_err());

    source.inner.feedback.cutscene_camera.zoom_factor = 1.0;
    source.inner.control.rng = super::super::SimulationRng::with_original_replay(vec![1]);
    assert!(source.capture_persisted_state().is_err());
    assert!(serde_json::to_vec(&source).is_err());
}

#[test]
fn persisted_projection_matches_disk_reconstruction_and_reattaches_script_resources() {
    let (mut source, assets, program, _) = scripted_snapshot_fixture();
    source
        .inner
        .ai
        .global
        .primary_target_multiplicity_initialized = true;
    let raw = source.clone();
    let projection = source.capture_persisted_state().unwrap();
    assert_eq!(
        serde_json::to_vec(&projection).unwrap(),
        serde_json::to_vec(&source).unwrap()
    );
    let projected = Engine::from_persisted_state(projection);
    let disk = decoded_engine(&source);
    assert_eq!(
        projected.encode_native_snapshot(),
        disk.encode_native_snapshot()
    );
    assert_eq!(
        crate::replay::state_hash(&projected),
        crate::replay::state_hash(&disk)
    );
    assert!(
        !projected
            .inner
            .ai
            .global
            .primary_target_multiplicity_initialized
    );
    assert!(raw.inner.ai.global.primary_target_multiplicity_initialized);
    assert!(std::sync::Arc::ptr_eq(
        &raw.inner.scripts.mission.as_ref().unwrap().manager.program,
        &program
    ));
    assert!(!std::sync::Arc::ptr_eq(
        &projected
            .inner
            .scripts
            .mission
            .as_ref()
            .unwrap()
            .manager
            .program,
        &program
    ));
    let mut projected_display = super::super::HostDisplayState::default();
    let mut disk_display = super::super::HostDisplayState::default();
    let projected =
        Engine::restore_from_snapshot(&mut projected_display, projected, &assets).unwrap();
    let disk = Engine::restore_from_snapshot(&mut disk_display, disk, &assets).unwrap();
    projected.inner.scripts.assert_native_attachments_ready();
    assert!(std::sync::Arc::ptr_eq(
        &projected
            .inner
            .scripts
            .mission
            .as_ref()
            .unwrap()
            .manager
            .program,
        &program
    ));
    assert_eq!(
        projected.encode_native_snapshot(),
        disk.encode_native_snapshot()
    );
    assert_eq!(
        crate::replay::state_hash(&projected),
        crate::replay::state_hash(&disk)
    );
}

#[test]
fn failed_construction_returns_the_same_campaign_allocation() {
    let mut profiles = crate::profiles::ProfileManager::default();
    profiles
        .missions
        .push(crate::profiles::MissionProfile::default());
    profiles.soldiers.push(crate::profiles::SoldierProfile {
        filename: "missing-construction-test-sprite".to_owned(),
        profile_name: "missing-construction-test-profile".to_owned(),
        ..crate::profiles::SoldierProfile::default()
    });

    let mut campaign = crate::campaign::Campaign::default();
    campaign.missions.push(crate::mission::Mission {
        profile_idx: Some(0),
        ..crate::mission::Mission::default()
    });
    campaign.current_mission_idx = Some(0);
    campaign.missions.reserve_exact(257);
    assert!(!campaign.missions.is_empty());
    let missions = campaign.missions.as_ptr();
    let mission_capacity = campaign.missions.capacity();

    let mut assets = LevelAssets::new();
    assets.profile_manager = std::sync::Arc::new(profiles);
    let mut loaded = crate::level_data::LoadedLevel::empty();
    loaded.mission.soldiers.push(crate::level_data::RawSoldier {
        position_x: 0,
        position_y: 0,
        direction: 0,
        action: 0,
        obstacle_index: 0,
        sector: 0,
        layer: 0,
        material: 0,
        profile_number: 0,
        profile_id: None,
        allegiance: None,
        command_interface: crate::human_control::CommandInterface::None,
        mission_role: crate::human_control::MissionRole::Combatant,
        combat_stance: crate::human_control::CombatStance::Aggressive,
        revealed: false,
        staged: false,
        tower_guard: false,
        company_number: 0,
        drunk_level: 0,
        money: 0,
        subordinate_ids: Vec::new(),
        path_id: 0,
        alert_path_id: 0,
        script_class: None,
    });

    let result = Engine::new_preserving_campaign(EngineArgs {
        campaign,
        level: LevelLoadArgs {
            assets: &mut assets,
            level_directory: "",
            progress: &mut |_| {},
            loaded,
            bg_pixel_dims: (0.0, 0.0),
        },
        ground_mark_sprite: None,
        titbit_row_frame_counts: Vec::new(),
        rng_seed: 0,
        original_rng_replay: None,
        sim_config: SimConfig::default(),
    });

    let (error, returned) = match result {
        Ok(_) => panic!("missing sprite must fail construction"),
        Err(failure) => failure,
    };
    assert!(matches!(error, EngineError::ProfileSpriteLoadFailed { .. }));
    assert_eq!(returned.missions.as_ptr(), missions);
    assert_eq!(returned.missions.capacity(), mission_capacity);
    assert_eq!(returned.current_mission_idx, Some(0));
}

/// Serialized camera state belongs to the snapshot; the previous live
/// engine is not an attachment source. Only immutable `LevelAssets` are
/// admitted by the preparation path.
#[test]
fn restore_uses_snapshot_camera_state_not_previous_engine() {
    let mut source_inner = EngineInner::new();

    source_inner.feedback.cutscene_camera.level_size =
        crate::coordinates::MapSize::new(1234.0, 5678.0);

    let source = Engine {
        inner: source_inner,
        bootstrap_open: false,
    };

    let json = serde_json::to_string(&source).expect("serialize");
    let decoded: Engine = serde_json::from_str(&json).expect("deserialize");

    let mut display = crate::engine::HostDisplayState::default();
    let restored = Engine::restore_from_snapshot(&mut display, decoded, &LevelAssets::new())
        .expect("restore compatible snapshot");

    assert_eq!(
        restored.inner.feedback.cutscene_camera.level_size,
        crate::coordinates::MapSize::new(1234.0, 5678.0)
    );
}

#[test]
fn try_restore_rejects_mismatched_runtime_lengths_without_mutating_live_engine() {
    let mut live_inner = EngineInner::new();
    live_inner.feedback.cutscene_camera.level_size =
        crate::coordinates::MapSize::new(1234.0, 5678.0);
    let live = Engine {
        inner: live_inner,
        bootstrap_open: false,
    };

    let mut malformed_inner = EngineInner::new();
    malformed_inner.world.fast_grid_mut().line_active.push(true);
    let malformed = Engine {
        inner: malformed_inner,
        bootstrap_open: false,
    };

    let mut display = crate::engine::HostDisplayState::default();
    let error = Engine::restore_from_snapshot(&mut display, malformed, &LevelAssets::new())
        .err()
        .expect("malformed snapshot must be rejected");
    assert_eq!(
        error,
        SnapshotRestoreError::FastGridLengthMismatch {
            component: SnapshotGridComponent::Lines,
            snapshot_len: 1,
            level_len: 0,
        }
    );
    assert_eq!(
        live.inner.feedback.cutscene_camera.level_size,
        crate::coordinates::MapSize::new(1234.0, 5678.0),
        "validation must happen before replacing the live engine"
    );
}

#[test]
fn try_restore_rejects_world_parallel_mismatch_before_mutating_live_engine() {
    let live = Engine {
        inner: EngineInner::new(),
        bootstrap_open: false,
    };
    let mut malformed_inner = EngineInner::new();
    malformed_inner
        .script_domains
        .zones
        .scripts
        .push(crate::sector::ScriptSectorData::new());
    let malformed = Engine {
        inner: malformed_inner,
        bootstrap_open: false,
    };

    let mut display = crate::engine::HostDisplayState::default();
    let error = Engine::restore_from_snapshot(&mut display, malformed, &LevelAssets::new())
        .err()
        .expect("malformed snapshot must be rejected");
    assert_eq!(
        error,
        SnapshotRestoreError::WorldInvariantViolation {
            detail: "script-zone runtime length 1 does not match level zone-index length 0"
                .to_owned(),
        }
    );
    assert!(live.inner.script_domains.zones.scripts.is_empty());
}

#[test]
fn network_adoption_preserves_serialized_sequence_index_without_save_repair() {
    let (mut source, assets) = frame_api_fixture();
    let owner = source
        .inner
        .add_test_entity(crate::engine::test_support::actors::make_test_pc(
            crate::element::Posture::Upright,
        ));
    let id = source.inner.orders.sequence_manager.insert_element(
        crate::sequence::SequenceElement::new_generic(
            1,
            crate::element::Command::Generic,
            Some(owner),
        ),
    );
    // Keep the manager's serialized index at the captured dispatch boundary.
    // Rebuilding it from the element's newer state changes the wire payload.
    source
        .inner
        .orders
        .sequence_manager
        .get_sequence_mut(id)
        .unwrap()
        .elements[0]
        .state = crate::sequence::SequenceState::Done;
    let bytes = source.encode_native_snapshot();
    let decoded = Engine::decode_native_snapshot(&bytes).unwrap();
    let adopted = Engine::adopt_authoritative_snapshot(decoded, &assets).unwrap();
    assert_eq!(adopted.encode_native_snapshot(), bytes);
    assert_eq!(
        crate::replay::state_hash(&adopted),
        crate::replay::state_hash(&source)
    );
}

#[test]
fn network_adoption_is_fully_attached_and_preserves_hash_and_sequences() {
    let (source, assets, program, sequence_id) = scripted_snapshot_fixture();
    let source_hash = crate::replay::state_hash(&source);
    let snapshot = decoded_engine(&source);
    let live =
        Engine::adopt_authoritative_snapshot(snapshot, &assets).expect("adopt compatible snapshot");

    assert_eq!(crate::replay::state_hash(&live), source_hash);
    live.inner.scripts.assert_native_attachments_ready();
    let script = live.inner.scripts.mission.as_ref().expect("adopted script");
    assert!(std::sync::Arc::ptr_eq(&script.manager.program, &program));
    assert!(std::sync::Arc::ptr_eq(
        &script.bindings.profile_manager,
        &assets.profile_manager
    ));
    assert_eq!(
        live.inner
            .orders
            .sequence_manager
            .get_sequence(sequence_id)
            .map(|sequence| sequence.id),
        Some(sequence_id),
        "serialized sequences must be addressable after lookup indices rebuild"
    );
}

#[test]
fn save_restore_attaches_before_fixups_and_requests_redraw() {
    let (mut source, assets, program, _) = scripted_snapshot_fixture();
    source.inner.feedback.cutscene_camera.level_size =
        crate::coordinates::MapSize::new(4096.0, 4096.0);
    source
        .inner
        .feedback
        .cutscene_camera
        .display
        .background_transform
        .zoom_to_up = true;
    source.inner.feedback.cutscene_camera.zoom_init_done = true;
    let snapshot = decoded_engine(&source);
    let mut display = super::super::HostDisplayState::default();

    let observed_fixups = std::cell::Cell::new(false);
    let live =
        Engine::restore_from_snapshot_with_observer(&mut display, snapshot, &assets, |inner| {
            observed_fixups.set(true);
            assert!(
                !inner.is_zooming(),
                "restore must finish camera fixups before notification"
            );
            assert!(!inner.feedback.cutscene_camera.zoom_init_done);
        })
        .expect("restore compatible save snapshot");
    assert!(observed_fixups.get());

    live.inner.scripts.assert_native_attachments_ready();
    let script = live
        .inner
        .scripts
        .mission
        .as_ref()
        .expect("restored script");
    assert!(std::sync::Arc::ptr_eq(&script.manager.program, &program));
    assert_eq!(display.display_op, crate::engine::DisplayOpCode::Redraw);
}

#[test]
fn failed_attachment_preflight_does_not_mutate_live_engine() {
    let (source, mut assets, _, _) = scripted_snapshot_fixture();
    let snapshot = decoded_engine(&source);
    assets.scripts.mission_programs = std::sync::Arc::new(std::collections::BTreeMap::new());

    let mut live_inner = EngineInner::new();
    live_inner.control.frame_counter = 77;
    let live = Engine {
        inner: live_inner,
        bootstrap_open: false,
    };
    let before_hash = crate::replay::state_hash(&live);

    let error = Engine::adopt_authoritative_snapshot(snapshot, &assets)
        .err()
        .expect("snapshot with missing attachment must be rejected");
    assert!(matches!(
        error,
        SnapshotRestoreError::AttachmentFailure { ref detail }
            if detail.contains("missing mission script program 'snapshot_attachment_test'")
    ));
    assert_eq!(crate::replay::state_hash(&live), before_hash);
    assert_eq!(live.frame_counter(), 77);
}

#[test]
fn adoption_rejects_wrong_loaded_mission_identity() {
    let (source, mut assets, _, _) = scripted_snapshot_fixture();
    let snapshot = decoded_engine(&source);
    assets.scripts.mission_name = Some("different_mission".to_owned());
    let live = Engine {
        inner: EngineInner::new(),
        bootstrap_open: false,
    };

    let error = Engine::adopt_authoritative_snapshot(snapshot, &assets)
        .err()
        .expect("snapshot for wrong mission must be rejected");
    assert!(matches!(
        error,
        SnapshotRestoreError::AttachmentFailure { ref detail }
            if detail.contains("does not match loaded mission script 'different_mission'")
    ));
    assert!(live.inner.scripts.mission.is_none());
}

#[test]
fn adoption_rejects_mobile_count_from_level_assets_atomically() {
    let mut assets = LevelAssets::new();
    assets.entities.mobile_element_count = 1;
    let snapshot = Engine {
        inner: EngineInner::new(),
        bootstrap_open: false,
    };
    let mut live_inner = EngineInner::new();
    live_inner.control.frame_counter = 91;
    let live = Engine {
        inner: live_inner,
        bootstrap_open: false,
    };
    let before_hash = crate::replay::state_hash(&live);

    let error = Engine::adopt_authoritative_snapshot(snapshot, &assets)
        .err()
        .expect("snapshot with wrong mobile count must be rejected");
    assert_eq!(
        error,
        SnapshotRestoreError::WorldInvariantViolation {
            detail: "snapshot mobile-element count 0 does not match loaded level count 1"
                .to_owned()
        }
    );
    assert_eq!(crate::replay::state_hash(&live), before_hash);
    assert_eq!(live.frame_counter(), 91);
}

#[test]
fn adoption_rejects_malformed_fog_grid_atomically() {
    let assets = LevelAssets::new();
    let mut malformed_inner = EngineInner::new();
    malformed_inner.set_level_size(192.0, 144.0);
    malformed_inner
        .players
        .fog_of_war
        .corrupt_visible_region_for_test();
    let snapshot = Engine {
        inner: malformed_inner,
        bootstrap_open: false,
    };

    let mut live_inner = EngineInner::new();
    live_inner.control.frame_counter = 92;
    let live = Engine {
        inner: live_inner,
        bootstrap_open: false,
    };
    let before_hash = crate::replay::state_hash(&live);

    let error = Engine::adopt_authoritative_snapshot(snapshot, &assets)
        .err()
        .expect("malformed fog grid must be rejected");
    assert_eq!(
        error,
        SnapshotRestoreError::FogOfWarInvariantViolation {
            detail: "uninitialized fog state must be the exact empty 0x0 state".to_owned(),
        }
    );
    assert_eq!(crate::replay::state_hash(&live), before_hash);
    assert_eq!(live.frame_counter(), 92);
}

/// Issue #90: a decoded save can name a character profile that ordinary
/// campaign-peasant preloading never loads (crash bundle
/// 7c0fcc2e9196b6ce, entity 51 `RobinHood/Robin des bois`). The profile
/// exists in the attached mission resources, so restoration must preload
/// that exact serialized key before world preflight.
#[test]
fn snapshot_restore_preloads_serialized_sprite_profile() {
    const KEY: &str = "RobinHood/Robin des bois";
    const ALT_KEY: &str = "RobinHood/Robin des villes";
    const SIGNATURE: u32 = 0x90F1_90F1;

    let (mut source, mut assets) = frame_api_fixture();
    let scripts = std::sync::Arc::new(vec![{
        let mut row = crate::sprite_script::SpriteScript::default();
        row.action_id = 0;
        row.frame_ids = vec![9001];
        row.delays = vec![1];
        row
    }]);
    let alt_scripts = std::sync::Arc::new(vec![{
        let mut row = crate::sprite_script::SpriteScript::default();
        row.action_id = 0;
        row.frame_ids = vec![9002];
        row.delays = vec![1];
        row
    }]);
    let info = crate::sprite_script::SpriteInfo {
        scripts: scripts.clone(),
        conversion: std::sync::Arc::new(vec![
            crate::sprite_script::UNMAPPED;
            crate::sprite_script::NONANIMATION_END
        ]),
        size: crate::coordinates::SpriteSize::new(32.0, 64.0),
        center: crate::coordinates::SpriteAnchor::new(16.0, 32.0),
    };
    let alt_info = crate::sprite_script::SpriteInfo {
        scripts: alt_scripts.clone(),
        conversion: std::sync::Arc::new(vec![
            crate::sprite_script::UNMAPPED;
            crate::sprite_script::NONANIMATION_END
        ]),
        size: crate::coordinates::SpriteSize::new(32.0, 64.0),
        center: crate::coordinates::SpriteAnchor::new(16.0, 32.0),
    };
    let profiles = [
        ("Robin des bois".to_owned(), info),
        ("Robin des villes".to_owned(), alt_info),
    ];
    let resources = crate::sprite_script::MissionResourceEnvironment::default()
        .with_parsed_rhs([("Data/Characters/RobinHood.rhs", SIGNATURE, &profiles[..])])
        .expect("sprite resource fixture");
    assets.sprite_scriptor = std::sync::Arc::new(
        crate::sprite_script::SpriteScriptor::with_resources(std::sync::Arc::new(resources)),
    );
    assets.bank_signature = SIGNATURE;

    let owner = source
        .inner
        .add_test_entity(crate::engine::test_support::actors::make_test_pc(
            crate::element::Posture::Upright,
        ));
    let sprite = source
        .inner
        .world
        .entities
        .get_mut(owner)
        .expect("snapshot PC")
        .sprite_mut();
    sprite.profile_cache_key = KEY.to_owned();
    sprite.alternate_profile_cache_key = ALT_KEY.to_owned();

    assert!(
        assets.sprite_scriptor.get(KEY).is_none(),
        "the snapshot key must be absent from ordinary preloading for this to be a regression"
    );
    assert!(
        assets.sprite_scriptor.get(ALT_KEY).is_none(),
        "the alternate snapshot key must be absent too"
    );
    let snapshot = decoded_engine(&source);
    let restored = Engine::restore_from_snapshot(
        &mut crate::engine::HostDisplayState::default(),
        snapshot,
        &assets,
    )
    .expect("snapshot-named sprite profile must be preloaded before world preflight");

    let attached = restored.inner.get_entity(owner).expect("restored PC");
    assert_eq!(attached.sprite().profile_cache_key, KEY);
    assert!(
        std::sync::Arc::ptr_eq(&attached.sprite().scripts, &scripts),
        "restored sprite must carry the script table from the preloaded profile"
    );
    assert_eq!(attached.sprite().alternate_profile_cache_key, ALT_KEY);
    assert!(
        std::sync::Arc::ptr_eq(
            attached
                .sprite()
                .alternate_scripts
                .as_ref()
                .expect("attached alternate scripts"),
            &alt_scripts
        ),
        "the serialized alternate key must be preloaded and attached too"
    );
}

/// A genuinely absent profile stays an explicit failure: no fallback sprite
/// and no relaxed preflight. The error keeps the existing world-invariant
/// class and names the missing serialized key.
#[test]
fn snapshot_restore_reports_absent_sprite_profile_explicitly() {
    const KEY: &str = "MissingCharacter/Missing profile";

    let (mut source, mut assets) = frame_api_fixture();
    let resources = crate::sprite_script::MissionResourceEnvironment::default()
        .with_parsed_rhs([] as [(&str, u32, &[(String, crate::sprite_script::SpriteInfo)]); 0])
        .expect("empty sprite resource fixture");
    assets.sprite_scriptor = std::sync::Arc::new(
        crate::sprite_script::SpriteScriptor::with_resources(std::sync::Arc::new(resources)),
    );

    let owner = source
        .inner
        .add_test_entity(crate::engine::test_support::actors::make_test_pc(
            crate::element::Posture::Upright,
        ));
    source
        .inner
        .world
        .entities
        .get_mut(owner)
        .expect("snapshot PC")
        .sprite_mut()
        .profile_cache_key = KEY.to_owned();

    let scriptor_before = assets.sprite_scriptor.clone();
    let snapshot = decoded_engine(&source);
    let error = Engine::restore_from_snapshot(
        &mut crate::engine::HostDisplayState::default(),
        snapshot,
        &assets,
    )
    .err()
    .expect("an absent profile must still fail restoration");
    assert!(
        matches!(error, SnapshotRestoreError::WorldInvariantViolation { ref detail }
        if detail.contains(&format!(
            "sprite cache miss while attaching primary profile '{KEY}'"
        ))),
        "missing profile must keep the explicit cache-miss error: {error:?}"
    );
    assert!(std::sync::Arc::ptr_eq(
        &assets.sprite_scriptor,
        &scriptor_before
    ));
    assert!(assets.sprite_scriptor.get(KEY).is_none());
}

#[test]
fn snapshot_restore_rejects_fx_profile_found_only_in_character_context() {
    const KEY: &str = "WrongContext/FX profile";
    const SIGNATURE: u32 = 0x90F1_90F1;

    let (mut source, mut assets) = frame_api_fixture();
    let info = crate::sprite_script::SpriteInfo {
        scripts: std::sync::Arc::new(Vec::new()),
        conversion: std::sync::Arc::new(vec![
            crate::sprite_script::UNMAPPED;
            crate::sprite_script::NONANIMATION_END
        ]),
        size: crate::coordinates::SpriteSize::new(1.0, 1.0),
        center: crate::coordinates::SpriteAnchor::new(0.0, 0.0),
    };
    let profiles = [("FX profile".to_owned(), info)];
    let resources = crate::sprite_script::MissionResourceEnvironment::default()
        .with_parsed_rhs([("Data/Characters/WrongContext.rhs", SIGNATURE, &profiles[..])])
        .expect("wrong-context sprite resource fixture");
    assets.sprite_scriptor = std::sync::Arc::new(
        crate::sprite_script::SpriteScriptor::with_resources(std::sync::Arc::new(resources)),
    );
    assets.bank_signature = SIGNATURE;

    let mut element = crate::element::ElementData::default();
    element.kind = crate::element::ElementKind::Fx;
    element.sprite.profile_cache_key = KEY.to_owned();
    source
        .inner
        .add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
            element,
            fx: Default::default(),
        }));

    let snapshot = decoded_engine(&source);
    let error = Engine::restore_from_snapshot(
        &mut crate::engine::HostDisplayState::default(),
        snapshot,
        &assets,
    )
    .err()
    .expect("an FX profile found only in the character context must be rejected");
    assert!(
        matches!(error, SnapshotRestoreError::WorldInvariantViolation { ref detail }
        if detail.contains(&format!(
            "sprite cache miss while attaching primary profile '{KEY}'"
        ))),
        "wrong-context profile must keep the explicit cache-miss error: {error:?}"
    );
}

#[test]
fn snapshot_restore_rejects_alternate_profile_found_only_in_character_context() {
    const PRIMARY_KEY: &str = "ValidAnimation/Primary profile";
    const ALTERNATE_KEY: &str = "WrongContext/Alternate profile";
    const SIGNATURE: u32 = 0x90F1_90F1;

    let (mut source, mut assets) = frame_api_fixture();
    let info = crate::sprite_script::SpriteInfo {
        scripts: std::sync::Arc::new(Vec::new()),
        conversion: std::sync::Arc::new(vec![
            crate::sprite_script::UNMAPPED;
            crate::sprite_script::NONANIMATION_END
        ]),
        size: crate::coordinates::SpriteSize::new(1.0, 1.0),
        center: crate::coordinates::SpriteAnchor::new(0.0, 0.0),
    };
    let primary = [("Primary profile".to_owned(), info.clone())];
    let alternate = [("Alternate profile".to_owned(), info)];
    let resources = crate::sprite_script::MissionResourceEnvironment::default()
        .with_parsed_rhs([
            (
                "Data/Animations/ValidAnimation.rhs",
                SIGNATURE,
                &primary[..],
            ),
            (
                "Data/Characters/WrongContext.rhs",
                SIGNATURE,
                &alternate[..],
            ),
        ])
        .expect("alternate-context sprite resource fixture");
    assets.sprite_scriptor = std::sync::Arc::new(
        crate::sprite_script::SpriteScriptor::with_resources(std::sync::Arc::new(resources)),
    );
    assets.bank_signature = SIGNATURE;

    let mut element = crate::element::ElementData::default();
    element.kind = crate::element::ElementKind::Fx;
    element.sprite.profile_cache_key = PRIMARY_KEY.to_owned();
    element.sprite.alternate_profile_cache_key = ALTERNATE_KEY.to_owned();
    source
        .inner
        .add_test_entity(crate::element::Entity::Fx(crate::element::ElementFx {
            element,
            fx: Default::default(),
        }));

    let snapshot = decoded_engine(&source);
    let error = Engine::restore_from_snapshot(
        &mut crate::engine::HostDisplayState::default(),
        snapshot,
        &assets,
    )
    .err()
    .expect("an alternate profile found only in the character context must be rejected");
    assert!(
        matches!(error, SnapshotRestoreError::WorldInvariantViolation { ref detail }
        if detail.contains(&format!(
            "sprite cache miss while attaching alternate profile '{ALTERNATE_KEY}'"
        ))),
        "wrong-context alternate must keep the explicit cache-miss error: {error:?}"
    );
}

#[test]
fn journal_replays_paused_sound_resolutions_before_the_next_fifo_entry() {
    use crate::engine::{ExternalFacts, SimulationFrameInput, SoundBoundary};
    use crate::sim_timeline::{
        CommandJournal, ReplayError, SimSnapshot, replay_frames_to_frame, replay_journal_to_frame,
    };
    use crate::sound::{ExclamationGroup, PendingExclamation, ResolvedExclamation};

    let mut assets = LevelAssets::default();
    let mut engine = Engine::new_for_test(640.0, 480.0, Default::default(), &mut assets).unwrap();
    let sounds = [
        (111, 1313555539, 3, 24),
        (90, 1313621075, 3, 21),
        (94, 1465074771, 5, 32),
    ];
    for (actor_id, profile_id, exclamation_id, _) in sounds {
        engine
            .inner
            .feedback
            .sound_sim
            .pending_exclamations
            .push(PendingExclamation {
                actor_id,
                group: ExclamationGroup::Civilian,
                profile_id,
                exclamation_id,
                variant: -1,
            });
    }
    let resolve = |entries: &[(u32, u32, u16, u32)]| {
        SimulationFrameInput::no_hourglass().with_external_facts(
            ExternalFacts::default().with_sound_boundary(SoundBoundary::live(
                entries
                    .iter()
                    .map(|&(actor_id, profile_id, exclamation_id, duration_frames)| {
                        ResolvedExclamation {
                            actor_id,
                            identifier: (profile_id & 0xffff0000) | u32::from(exclamation_id),
                            exclamation_id,
                            duration_frames,
                        }
                    })
                    .collect(),
            )),
        )
    };
    let initial = SimSnapshot::new(0, &engine);
    let first = SimulationFrameInput::no_hourglass();
    let paused = resolve(&sounds[..1]);
    let next = resolve(&sounds[1..]);
    let mut journal = CommandJournal::default();
    engine.advance_frame(&assets, first.clone()).unwrap();
    journal.record_frame(0, first);
    engine.advance_frame(&assets, paused.clone()).unwrap();
    engine.advance_frame(&assets, next.clone()).unwrap();
    journal.record_frame_with_paused_inputs(1, next, vec![paused]);

    let (boundary, _) = replay_journal_to_frame(initial.clone(), &assets, 1, &journal).unwrap();
    assert_eq!(
        crate::replay::state_hash(&boundary.engine),
        crate::replay::state_hash(&initial.engine)
    );
    let (replayed, timing) =
        replay_journal_to_frame(initial.clone(), &assets, 2, &journal).unwrap();
    assert_eq!(timing.replayed_frames, 2);
    assert_eq!(
        crate::replay::state_hash(&replayed.engine),
        crate::replay::state_hash(&engine)
    );

    // Omitting the paused transaction reproduces the rejected FIFO. The
    // background checker must receive an error rather than panic.
    let error = replay_frames_to_frame(initial, &assets, 2, |frame| journal.frame_for(frame))
        .err()
        .expect("missing sound boundary is rejected");
    assert!(matches!(error, ReplayError::Admission { frame: 1, .. }));
}

#[test]
fn cold_construction_detaches_production_sectors_from_previous_world() {
    let mut campaign = crate::campaign::Campaign::default();
    let sector = &mut campaign.production_sectors[5];
    sector.script_zone = Some(3);
    sector.amount = 17;
    let inner = super::super::EngineInner::new_with_campaign(campaign);
    let sector = &inner.campaign().production_sectors[5];
    assert_eq!(sector.script_zone, None);
    assert_eq!(sector.amount, 17);
}

#[test]
fn missing_waypoint_script_is_a_recoverable_content_error() {
    let inner = EngineInner::new();
    let mut assets = LevelAssets::new();
    assets.navigation.hiking_paths = vec![crate::level_data::RawHikingPath {
        waypoints: vec![crate::level_data::RawWaypoint {
            x: 0,
            y: 0,
            sector: 0,
            level: 0,
            command: crate::level_data::WaypointCommand::Script("prova".into()),
        }],
    }]
    .into();
    let error = inner
        .validate_mission_script_classes(&assets)
        .unwrap_err()
        .to_string();
    assert!(error.contains("prova"));
    assert!(error.contains("path 0, wp 0"));
    assert!(error.contains("matching level and script files"));
}

/// D21 / #128: the host stalls on `LeaveMissionNow` while a predicting seat
/// runs ahead, so several replicated inputs arrive together and are spliced
/// into earlier frames by one rollback. Frame 50's hash comparison is
/// invalidated by that chain, and frame 75 is where the seats used to
/// disagree. This pins the engine side of that shape: a host whose commands
/// land at their target frames and a seat that predicts past them and then
/// replays the corrected journal must reach the same full `EngineInner`
/// state hash at the comparison frame. The process-row precondition — never
/// *posting* a replicated command while the cursors are apart — is owned by
/// `scripts/validation/multiplayer_e2e.py::ScenarioRun::wait_for_cursors`.
#[test]
fn leave_echo_converges_after_batched_late_inputs_at_the_comparison_frame() {
    use crate::coordinates::MapPoint;
    use crate::player_command::{PlayerId, PlayerInput};
    use crate::sim_timeline::{CommandJournal, SimSnapshot, replay_journal_to_frame};

    let (mut base, assets) = frame_api_fixture();
    for _ in 0..41 {
        base.advance_frame(&assets, SimulationFrameInput::default())
            .expect("advance to checkpoint");
    }
    let checkpoint = SimSnapshot::new(41, &base);

    // Five orientation echoes plus the lock toggle and the replicated leave
    // decision, all stamped at the frames the stalled host would have sent
    // them. The predicting seat has already consumed frames 42..51 when the
    // batch arrives.
    let mut commands: Vec<(u32, PlayerInput)> = Vec::new();
    for frame in 42..=47 {
        commands.push((
            frame,
            PlayerInput::new(
                PlayerId::HOST,
                PlayerCommand::PerformOrientation {
                    mouse_map: MapPoint::new(673.0 + frame as f32, 2162.0),
                },
            ),
        ));
    }
    commands.push((45, PlayerInput::host(PlayerCommand::SetLockAlt(true))));
    commands.push((46, PlayerInput::host(PlayerCommand::QuitMissionRequested)));

    let mut forward = base.clone();
    let mut by_frame: std::collections::BTreeMap<u32, Vec<PlayerInput>> =
        std::collections::BTreeMap::new();
    for (frame, input) in &commands {
        by_frame.entry(*frame).or_default().push(input.clone());
    }
    for frame in 42..=75 {
        let inputs = by_frame.remove(&frame).unwrap_or_default();
        forward
            .advance_frame(&assets, SimulationFrameInput::from_player_inputs(inputs))
            .expect("forward frame");
    }

    let mut journal = CommandJournal::default();
    for frame in 41..=75 {
        journal.record_frame(frame, SimulationFrameInput::default());
    }
    for (frame, input) in commands {
        assert!(journal.append_input(frame, input));
    }
    let (restored, _) = replay_journal_to_frame(checkpoint, &assets, 75, &journal)
        .expect("replay corrected journal");
    let forward_hash = crate::replay::state_hash(&forward);
    let replayed_hash = crate::replay::state_hash(&restored.engine);
    assert_eq!(
        forward_hash, replayed_hash,
        "a batched late leave echo must not desync the comparison frame \
         (forward={forward_hash:016x}, replayed={replayed_hash:016x})"
    );
}

/// D24 / #110: after the mission-1 to mission-2 generation handoff the two
/// seats both publish `PerformOrientation` every frame. The first desync in
/// the evidence follows a one-frame rollback at absolute frame 175, and the
/// per-field diff showed the divergence in sequence/order allocation rather
/// than campaign or achievement state. This is the named engine regression
/// the row requires: two seats' replicated orientation commands applied at
/// their target frame on one engine and a frame late on the other must still
/// reach the same full state hash at frame 175. An earlier single-PC version
/// was green, so this keeps both seats and both players' command stream;
/// the remaining process-level claim still needs H36's gated evidence.
#[test]
fn two_seat_orientation_late_rewind_matches_at_frame_175() {
    use crate::coordinates::MapPoint;
    use crate::element::{ActorPc, Entity, PcData};
    use crate::player_command::{PlayerId, PlayerInput};
    use crate::profiles::Action;

    fn fixture() -> (Engine, LevelAssets) {
        let (mut engine, mut assets) = frame_api_fixture();
        let profiles = std::sync::Arc::make_mut(&mut assets.profile_manager);
        profiles
            .characters
            .push(crate::profiles::CharacterProfile::default());
        profiles
            .characters
            .push(crate::profiles::CharacterProfile::default());
        while engine.inner.players.seats.len() < 2 {
            engine
                .inner
                .players
                .seats
                .push(crate::engine::SeatState::default());
        }
        for seat in 0..2 {
            let pc = engine.inner.add_test_entity(Entity::Pc(ActorPc {
                element: Default::default(),
                actor: Default::default(),
                human: Default::default(),
                pc: PcData::default(),
            }));
            engine.inner.world.pc_ids.push(pc);
            engine.inner.players.seats[seat].selection.push(pc);
            engine.inner.players.seats[seat].selected_action = Action::Bow;
        }
        engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
        (engine, assets)
    }

    const TARGET: u32 = 175;
    let commands: Vec<(u32, PlayerInput)> = (0..2)
        .map(|seat| {
            (
                TARGET,
                PlayerInput::new(
                    PlayerId(seat),
                    PlayerCommand::PerformOrientation {
                        mouse_map: MapPoint::new(673.0 + seat as f32, 2162.0),
                    },
                ),
            )
        })
        .collect();
    let (mut forward, assets) = fixture();
    let (mut replayed, _) = fixture();
    for _ in 0..TARGET - 1 {
        forward
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("forward frame before orientation");
        replayed
            .advance_frame(&assets, SimulationFrameInput::default())
            .expect("replay frame before orientation");
    }
    forward
        .advance_frame(
            &assets,
            SimulationFrameInput::from_player_inputs(
                commands.iter().map(|(_, c)| c.clone()).collect(),
            ),
        )
        .expect("host applies both orientation commands at the target frame");
    replayed
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("predicting seat's frame before the late echoes");
    replayed
        .advance_frame(
            &assets,
            SimulationFrameInput::from_player_inputs(
                commands.into_iter().map(|(_, c)| c).collect(),
            ),
        )
        .expect("predicting seat replays both echoes a frame late");
    // The forward seat has applied the command at 175 and stopped; the
    // predicting seat consumed frame 176 before replaying it. Advance the
    // forward tick once more so both hashes name the same absolute frame.
    forward
        .advance_frame(&assets, SimulationFrameInput::default())
        .expect("forward seat's matching frame 176");

    let forward_hash = crate::replay::state_hash(&forward);
    let replayed_hash = crate::replay::state_hash(&replayed);
    assert_eq!(
        forward_hash, replayed_hash,
        "two seats' late orientation echoes must not desync at frame 175 \
         (forward={forward_hash:016x}, replayed={replayed_hash:016x})"
    );
}

/// D30/RH-028: a snapshot whose budget was never serialized (pre-feature
/// save) decodes with an all-zero budget and no authored entries. Restore
/// must re-derive both from the retained authored assets, while a
/// current-version snapshot (nonzero total) stays byte-identical.
#[test]
fn restore_rederives_offmap_budget_and_entries_from_authored_assets() {
    use crate::coordinates::MapPoint;
    use crate::level_data::{RawReinforcementBudget, ReinforcementEntryKind};

    let authored = RawReinforcementBudget {
        total: 4,
        concurrent: 2,
        cooldown_ticks: 250,
    };
    let template = crate::ai::OffmapEntry {
        kind: ReinforcementEntryKind::Road,
        point_out: MapPoint::new(-10.0, 5.0),
        point_in: MapPoint::new(10.0, 5.0),
        target: MapPoint::new(30.0, 5.0),
        layer: 0,
        sector: None,
        direction: 1,
    };

    let mut assets = LevelAssets::new();
    assets.reinforcement_budget = Some(authored);
    assets.offmap_entry_template = vec![template.clone()];

    // Pre-feature snapshot shape: zero budget, no entries.
    let legacy = Engine {
        inner: EngineInner::new(),
        bootstrap_open: false,
    };
    let mut display = crate::engine::HostDisplayState::default();
    let restored = Engine::restore_from_snapshot(&mut display, legacy, &assets)
        .expect("restore pre-feature snapshot");
    let budget = &restored.inner.ai.global.offmap_budget;
    assert_eq!(budget.total, 4);
    assert_eq!(budget.concurrent, 2);
    assert_eq!(budget.cooldown_ticks, 250);
    assert_eq!(budget.remaining, 4);
    assert_eq!(budget.live, 0);
    assert_eq!(restored.inner.ai.global.offmap_entries.len(), 1);
    assert_eq!(
        restored.inner.ai.global.offmap_entries[0].kind,
        template.kind
    );

    // The re-derived budget authorizes a summon at frame 0.
    let mut budget = restored.inner.ai.global.offmap_budget;
    assert!(
        budget.authorize(0),
        "summon gate must open after re-derivation"
    );

    // Current-version snapshot: nonzero budget and its own entries are
    // preserved exactly; authored assets do not overwrite them.
    let mut current_inner = EngineInner::new();
    current_inner.ai.global.offmap_budget = crate::ai::OffmapReinforcementBudget {
        total: 3,
        concurrent: 1,
        cooldown_ticks: 100,
        remaining: 2,
        live: 1,
        next_allowed_frame: 700,
    };
    let current = Engine {
        inner: current_inner,
        bootstrap_open: false,
    };
    let adopted =
        Engine::adopt_authoritative_snapshot(current, &assets).expect("adopt current snapshot");
    let budget = &adopted.inner.ai.global.offmap_budget;
    assert_eq!(
        (
            budget.total,
            budget.remaining,
            budget.live,
            budget.next_allowed_frame
        ),
        (3, 2, 1, 700)
    );
    assert!(adopted.inner.ai.global.offmap_entries.is_empty());

    // Zero-budget mission: authored total is zero too, so nothing is
    // derived (the network-adoption case stays untouched).
    let mut zero_assets = LevelAssets::new();
    zero_assets.reinforcement_budget = Some(RawReinforcementBudget::default());
    let zero = Engine {
        inner: EngineInner::new(),
        bootstrap_open: false,
    };
    let adopted_zero = Engine::adopt_authoritative_snapshot(zero, &zero_assets)
        .expect("adopt zero-budget snapshot");
    assert_eq!(adopted_zero.inner.ai.global.offmap_budget.total, 0);
}

/// D37: an engine adopted from the host's frame-1 network snapshot must
/// tick in lockstep with the host engine that produced the snapshot.
/// The H40 rejoin evidence adopts at frame 1 and first compares hashes at
/// frame 25 (`hash-equal(every=25)`), where the rejoined seat diverges
/// with no rollback (`last_rollback_path=none`) and no seat commands
/// beyond the frame-2 connect batch. This regression mirrors that shape
/// at engine level: bootstrap the host seat, snapshot at frame 1, adopt
/// into a fresh guest engine, then tick both with the host's frame-2
/// command batch (seat connect for the guest, minimap resize,
/// orientation) and empty frames through the frame-25 boundary,
/// asserting full `EngineInner::state_hash` equality at every frame via
/// `state_hash_domain_diff` attribution.
#[test]
fn adopted_frame1_guest_ticks_in_lockstep_with_host_through_frame_25() {
    use crate::coordinates::{MapPoint, ScreenPoint, ScreenSize};
    use crate::player_command::{PlayerCommand, PlayerId};

    fn d37_fixture() -> (Engine, LevelAssets) {
        let (mut engine, assets) = frame_api_fixture();
        engine.finish_mission_bootstrap(MissionBootstrapCompletion::StartClock);
        (engine, assets)
    }

    const BOUNDARY: u32 = 25;
    let (mut host, assets) = d37_fixture();
    host.connect_seat(&assets, PlayerId::HOST, "host".to_owned())
        .expect("bootstrap host seat");

    host.advance_frame(&assets, SimulationFrameInput::default())
        .expect("host frame 1");
    assert_eq!(host.frame_counter(), 1);
    let snapshot_bytes = host.encode_native_snapshot();
    let decoded = Engine::decode_native_snapshot(&snapshot_bytes).expect("decode frame-1 snapshot");
    let mut guest =
        Engine::adopt_authoritative_snapshot(decoded, &assets).expect("adopt frame-1 snapshot");
    assert_eq!(
        crate::replay::state_hash(&guest),
        crate::replay::state_hash(&host),
        "adopted guest must hash-match the host at the adopt instant"
    );

    let frame2_batch: Vec<SimCommand> = vec![
        PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::ConnectSeat {
                player_id: PlayerId(1),
                nickname: "peer1".to_owned(),
            },
        )
        .into(),
        PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::MinimapResize {
                base: ScreenPoint::new(941.0, 38.0),
                corner_size: ScreenSize::new(61.0, 52.0),
            },
        )
        .into(),
        PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::PerformOrientation {
                mouse_map: MapPoint::new(1425.0, 1000.0),
            },
        )
        .into(),
    ];
    for frame in 2..=BOUNDARY {
        let frame_input = if frame == 2 {
            SimulationFrameInput::new(frame2_batch.clone())
        } else if frame == 3 {
            SimulationFrameInput::new(vec![
                PlayerInput::new(
                    PlayerId(1),
                    PlayerCommand::MinimapResize {
                        base: ScreenPoint::new(941.0, 38.0),
                        corner_size: ScreenSize::new(61.0, 52.0),
                    },
                )
                .into(),
            ])
        } else {
            SimulationFrameInput::default()
        };
        host.advance_frame(&assets, frame_input.clone())
            .expect("host tick past adopt");
        guest
            .advance_frame(&assets, frame_input)
            .expect("guest tick past adopt");
        let host_hash = crate::replay::state_hash(&host);
        let guest_hash = crate::replay::state_hash(&guest);
        assert_eq!(
            guest_hash,
            host_hash,
            "D37: adopted guest diverged from host at frame {frame}: {}",
            crate::replay::state_hash_domain_diff(&host.inner, &guest.inner).map_or_else(
                || "no domain diff (fold differs?)".to_owned(),
                |d| d.to_string()
            )
        );
    }
    assert_eq!(host.frame_counter(), BOUNDARY);
    assert_eq!(guest.frame_counter(), BOUNDARY);
}
