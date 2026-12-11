//! Tier-1 synthetic determinism gate (Step B1): crafted in-memory scenarios
//! that tick libm transcendentals on a synthetic engine and pin the
//! per-25-frame `state_hash` chain. The same chains are the native-vs-wasm
//! comparison oracle: a cross-target libm difference that reaches hashed
//! state flips a link in exactly one chain.
//!
//! Scenarios (tick-reachable transcendentals in parentheses):
//! - `group_move_formation`: GroupMove with 3 PCs (f64 sin/cos formation
//!   offsets, heading cos/sin while walking).
//! - `melee_push_strike`: PushAside sword strike (f64 sin/cos in
//!   `push_strike_basis`).
//! - `bow_shot_elevation`: elevated arrow flight (f32 `acos` orientation).
//! - `drunk_vision_cone`: blood-alcohol NPC view refresh (sin/cos cone
//!   wobble, `atan` view angle).
//! - `fog_of_war_circles`: fog enabled (sin/cos visibility circles).
//!
//! Fixed seed: `EngineInner::new()` uses the deterministic zero seed, and
//! command admission uses `sim_rng::test_context()`. No licensed data, no
//! wall clock. Goldens below were generated on native x86_64 Linux
//! (rustc nightly pinned by flake.lock) and pinned after first run.
//!
//! Wasm verdict (verified locally, Chrome 158 + wasm-bindgen-test-runner
//! 0.2.129, module linked with the same `wasm-dev` profile the
//! browser-audio gate uses): all five chains are bit-identical to the
//! native goldens — no cross-target float divergence on the exercised
//! paths today. CI re-proves this in the browser-audio suite
//! (`lifecycle_gate.py` builds and runs this module for wasm32).

use super::*;
use crate::coordinates::{MapPoint, MapSize, MapVec, MoveBox, WorldPoint3D, WorldVec3D};
use crate::element::{Camp, Command, EntityId, Posture, TrajectoryPoint};
use crate::engine::TickCtx;
use crate::engine::test_support::actors::{TestActor, make_test_ai_soldier, make_test_pc};
use crate::player_command::PlayerCommand;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test;
#[cfg(target_arch = "wasm32")]
wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

const FRAMES: u32 = 100;

/// Placeholder goldens, replaced with generated native chains on first run.
const GOLDEN_GROUP_MOVE: [u64; 5] = [
    0x7cd1_6702_f2b2_012a,
    0xf7db_33da_8f3f_804b,
    0x78e9_b174_d55d_1a49,
    0xe7ca_e8be_d353_ec8f,
    0xac50_3a3e_e841_4afb,
];
const GOLDEN_MELEE_PUSH: [u64; 5] = [
    0xe45a_efd4_4057_a6dc,
    0x579e_affe_075f_30ab,
    0x3c50_e14b_4b5d_9e35,
    0x1ba0_8ffe_f693_9e4a,
    0xdac7_bf83_5985_ddd6,
];
const GOLDEN_BOW_SHOT: [u64; 5] = [
    0xb996_a1fc_3071_00c0,
    0xbfe1_2e21_bdbe_e6cc,
    0x218c_7495_f2fc_2364,
    0x5632_c87c_b28c_b466,
    0x0600_ab7d_e8f3_0866,
];
const GOLDEN_DRUNK_VISION: [u64; 5] = [
    0x80a1_e0bb_6f24_d020,
    0x1903_7a98_20d3_83cb,
    0xa666_3865_942d_441d,
    0xcb5f_ec19_a08a_82df,
    0x2b01_1c01_9264_3cdd,
];
const GOLDEN_FOG: [u64; 5] = [
    0x2cb3_5ed9_2439_98b7,
    0x0538_39f4_6485_c8f5,
    0xd706_8d4f_82e1_5ecb,
    0x0fed_95db_babc_b2be,
    0x84e2_1b70_1ca5_b441,
];

fn det_engine() -> EngineInner {
    let mut engine = EngineInner::new();
    engine.mission_domain.campaign.characters = vec![crate::campaign::PcDescription {
        character_profile_idx: Some(crate::profiles::CharacterProfileIdx(0)),
        ..Default::default()
    }];
    engine
}

/// One 1000x1000 walkable square sector (number 1, layer 0), as in the
/// group-move fixtures.
fn install_square_sector(engine: &mut EngineInner) -> crate::fast_find_grid::SectorIndex {
    use crate::coordinates::MapBBox;
    use crate::fast_find_grid::GridSector;
    use crate::sector::{SectorNumber, SectorType};

    engine.world.fast_grid_mut().size_map(64, 64);
    engine.world.fast_grid_mut().allocate_layers(1);
    let min = MapPoint::new(0.0, 0.0);
    let max = MapPoint::new(1000.0, 1000.0);
    let raw = engine.world.fast_grid_mut().add_sector(
        GridSector {
            points: vec![
                min,
                MapPoint::new(max.x, min.y),
                max,
                MapPoint::new(min.x, max.y),
            ],
            bounding_box: MapBBox::from_corners(min, max),
            sector_type: SectorType::MOTION | SectorType::AREA,
            sector_number: SectorNumber::new(1),
            ..Default::default()
        },
        0,
    );
    crate::fast_find_grid::SectorIndex::new(raw).expect("test sector index")
}

fn sector_handle(
    index: crate::fast_find_grid::SectorIndex,
) -> crate::position_interface::SectorHandle {
    crate::position_interface::SectorHandle::new(1)
        .expect("fixture sector handle")
        .with_arena_index(index)
}

fn place_actor(
    engine: &mut EngineInner,
    id: EntityId,
    pos: WorldPoint3D,
    handle: crate::position_interface::SectorHandle,
    index: crate::fast_find_grid::SectorIndex,
    direction: i16,
) {
    let entity = engine.ent_mut(id);
    // Move box first: the map box resyncs from it when position is set.
    entity
        .position_iface_mut()
        .set_move_box(MoveBox::from_corners(
            MapVec::new(-5.0, -5.0),
            MapVec::new(5.0, 5.0),
        ));
    entity.element_data_mut().set_position(pos);
    entity
        .element_data_mut()
        .set_position_map(MapPoint::new(pos.x, pos.y));
    entity
        .element_data_mut()
        .set_sector_topology(Some(handle), Some(index));
    entity.element_data_mut().set_direction_instantly(direction);
}

/// Complete runtime assets for the current roster, then restore the
/// scenario sector topology (completion may rebind positions).
fn complete_assets(
    engine: &mut EngineInner,
    handle: crate::position_interface::SectorHandle,
    index: crate::fast_find_grid::SectorIndex,
    ids: &[EntityId],
) -> LevelAssets {
    let mut assets = engine.test_runtime_assets();
    crate::engine::complete_test_runtime_fixture(engine, &mut assets);
    for &id in ids {
        engine
            .elem_mut(id)
            .set_sector_topology(Some(handle), Some(index));
    }
    assets
}

/// Bind per-direction walking scripts with nonzero frame distances so
/// movement orders actually translate (and tick heading trig), following
/// the bow-release fixture pattern.
fn bind_walking_sprites(engine: &mut EngineInner, ids: &[EntityId]) {
    let mut conversion = crate::engine::test_support::unmapped_conversion();
    conversion[crate::order::OrderType::WalkingUpright as usize] = 0;
    conversion[crate::order::OrderType::RunningUpright as usize] = 0;
    let scripts: Vec<crate::sprite_script::SpriteScript> = (0..16)
        .map(|_| crate::sprite_script::SpriteScript {
            action_done: 2,
            average_speed: 4.0,
            hotspot: crate::coordinates::SpriteLocalPoint::ZERO,
            sum_distance: 12,
            frame_ids: vec![1, 2, 3],
            delays: vec![1, 1, 1],
            distances: vec![4, 4, 4],
            offsets: vec![crate::coordinates::SpriteFrameOffset::ZERO; 3],
            sound_ids: vec![0, 0, 0],
            ..Default::default()
        })
        .collect();
    for &id in ids {
        let sprite = &mut engine.ent_mut(id).element_data_mut().sprite;
        sprite.scripts = std::sync::Arc::new(scripts.clone());
        sprite.conversion = std::sync::Arc::new(conversion.clone());
    }
}

/// Bind one generic script row for every order (fall/damage animations),
/// following the synthetic duel fixtures.
fn bind_generic_sprite(engine: &mut EngineInner, id: EntityId) {
    let entity = engine.ent_mut(id);
    entity.element_data_mut().sprite.scripts = std::sync::Arc::new(vec![
            crate::sprite_script::SpriteScript {
                action_done: 1,
                frame_ids: vec![0, 1, 2],
                delays: vec![1, 1, 1],
                distances: vec![0, 0, 0],
                offsets: vec![crate::coordinates::SpriteFrameOffset::ZERO; 3],
                sound_ids: vec![0, 0, 0],
                ..Default::default()
            };
            16
        ]);
    entity.element_data_mut().sprite.conversion =
        std::sync::Arc::new(vec![0; crate::sprite_script::NONANIMATION_END]);
}

/// Hash at frame 0, tick 100 hourglass frames, hash every 25 frames.
fn record_chain(engine: &mut EngineInner, assets: &LevelAssets) -> Vec<u64> {
    record_chain_with(engine, assets, |_| {})
}

fn record_chain_with(
    engine: &mut EngineInner,
    assets: &LevelAssets,
    mut per_frame: impl FnMut(&EngineInner),
) -> Vec<u64> {
    let mut display = HostDisplayState::default();
    let mut input = InputState::default();
    let mut dev = DevState::default();
    let mut chain = vec![crate::replay::state_hash(engine)];
    for frame in 1..=FRAMES {
        engine.perform_hourglass(&mut display, &mut input, assets, &mut dev);
        per_frame(engine);
        if frame % 25 == 0 {
            chain.push(crate::replay::state_hash(engine));
        }
    }
    chain
}

fn assert_chain(scenario: &str, chain: &[u64], golden: &[u64; 5]) {
    assert_eq!(
        chain,
        golden.as_slice(),
        "{scenario} determinism chain diverged from pinned native golden\n  actual:   {chain:#x?}\n  expected: {golden:#x?}"
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn determinism_gate_group_move_formation() {
    let mut engine = det_engine();
    let index = install_square_sector(&mut engine);
    let handle = sector_handle(index);

    let starts = [
        WorldPoint3D::new(100.0, 100.0, 0.0),
        WorldPoint3D::new(170.0, 100.0, 0.0),
        WorldPoint3D::new(135.0, 170.0, 0.0),
    ];
    let mut pcs = Vec::new();
    for (i, pos) in starts.iter().enumerate() {
        let pc = engine.add_test_entity(make_test_pc(Posture::Upright));
        // Distinct non-axis facing so heading trig is exercised on the walk.
        place_actor(&mut engine, pc, *pos, handle, index, (i as i16) * 3);
        pcs.push(pc);
    }
    bind_walking_sprites(&mut engine, &pcs);
    let assets = complete_assets(&mut engine, handle, index, &pcs);

    let sim = crate::sim_rng::test_context();
    engine.apply_command(
        &sim,
        &mut HostDisplayState::default(),
        &mut InputState::default(),
        &assets,
        &PlayerCommand::GroupMove {
            actors: pcs.clone(),
            destination: MapPoint::new(600.0, 620.0),
            running: false,
            show_marker: true,
            goal_override: Some((crate::sector::SectorNumber::new(1), 0)),
            goal_sector_index_override: Some(index),
            door_route_override: None,
            recorded_gate_routes: Vec::new(),
            recorded_failed_gate_routes: Vec::new(),
        },
    );

    let chain = record_chain(&mut engine, &assets);
    // The walk must actually have ticked: at least one PC moved.
    let moved = pcs.iter().any(|&pc| {
        let pos = engine.elem(pc).position_map();
        starts
            .iter()
            .all(|start| (pos.x - start.x).abs() > 0.01 || (pos.y - start.y).abs() > 0.01)
    });
    assert!(
        moved,
        "group-move scenario produced no movement: {chain:#x?}"
    );
    assert_chain("group_move_formation", &chain, &GOLDEN_GROUP_MOVE);
}

fn strike_to_animation(strike: crate::weapons::SwordStrike) -> crate::order::OrderType {
    use crate::order::OrderType;
    match strike {
        crate::weapons::SwordStrike::A => OrderType::StrikingStraightSword,
        crate::weapons::SwordStrike::B => OrderType::StrikingStraightStrongSword,
        crate::weapons::SwordStrike::C => OrderType::ExecutingSword,
        crate::weapons::SwordStrike::D => OrderType::StrikingLeftSword,
        crate::weapons::SwordStrike::E => OrderType::StrikingRightSword,
        crate::weapons::SwordStrike::F => OrderType::StrikingSemiroundLeftSword,
        crate::weapons::SwordStrike::G => OrderType::StrikingSemiroundRightSword,
        crate::weapons::SwordStrike::H => OrderType::StrikingRoundLeftSword,
        crate::weapons::SwordStrike::I => OrderType::StrikingRoundRightSword,
        crate::weapons::SwordStrike::Charge => OrderType::StrikingStraightStrongSword,
        crate::weapons::SwordStrike::SmalltalkLeft => OrderType::StrikingLeftSmalltalk,
        crate::weapons::SwordStrike::SmalltalkRight => OrderType::StrikingRightSmalltalk,
    }
}

fn install_melee_order(
    engine: &mut EngineInner,
    attacker: EntityId,
    target: EntityId,
    strike: crate::weapons::SwordStrike,
) -> crate::engine::tick::MeleeOwnerSelection {
    let order_type = strike_to_animation(strike);
    let sequence = engine.orders.sequence_manager.insert_element(
        crate::sequence::SequenceElement::new_interaction(
            1,
            strike.to_command(),
            Some(attacker),
            Some(target),
        ),
    );
    engine
        .orders
        .sequence_manager
        .start_sequence_level(sequence);
    let order_id = engine.orders.allocate_order_id();
    let mut order = crate::order::Order::new(order_type, 0.0, 0.0, order_id);
    order.antagonist = Some(target);
    engine
        .orders
        .sequence_manager
        .push_order_on(sequence, 0, order);
    engine.select_sequence_element(attacker, Some((sequence, 0)));
    engine.t_element_in_progress(&LevelAssets::default(), sequence, 0);

    let script = crate::sprite_script::SpriteScript {
        action_id: order_type as u16,
        action_done: 1,
        frame_ids: vec![1, 2, 3],
        delays: vec![0, 0, 0],
        distances: vec![0, 0, 0],
        offsets: vec![crate::coordinates::SpriteFrameOffset::ZERO; 3],
        sound_ids: vec![0, 0, 0],
        ..Default::default()
    };
    let mut conversion = crate::engine::test_support::unmapped_conversion();
    conversion[order_type as usize] = 0;
    let entity = engine.ent_mut(attacker);
    let position_iface = entity.element_data().sprite.position_iface.clone();
    let mut sprite = crate::sprite::Sprite::new(
        std::sync::Arc::new(vec![script; 16]),
        std::sync::Arc::new(conversion),
    );
    sprite.position_iface = position_iface;
    entity.element_data_mut().sprite = sprite;
    let direction = entity.element_data().direction() as u16;
    let sim = crate::sim_rng::test_context();
    let sprite = &mut entity.element_data_mut().sprite;
    assert_eq!(
        sprite.perform_action(
            &sim,
            Some(order_id),
            order_type,
            direction,
            crate::sprite::FrameProgression::Default,
            false,
        ),
        crate::sprite::MotionState::Start
    );
    while sprite.frames_from_now_till_action_done() > 0 {
        assert_eq!(
            sprite.perform_action(
                &sim,
                Some(order_id),
                order_type,
                direction,
                crate::sprite::FrameProgression::Default,
                false,
            ),
            crate::sprite::MotionState::InProgress
        );
    }
    crate::engine::tick::MeleeOwnerSelection {
        seq_id: sequence,
        elem_idx: 0,
        order_id,
    }
}

fn push_aside_assets() -> LevelAssets {
    use crate::weapons::SwordStrike;
    let mut profile_manager = crate::profiles::ProfileManager::new();
    let mut weapon = crate::profiles::HtHWeaponProfile::default();
    let thrust = &mut weapon.thrusts[SwordStrike::D as usize];
    thrust.kind = crate::profiles::WeaponThrustKind::PushAside;
    thrust.direction = crate::profiles::WeaponThrustDirection::LeftToRight;
    thrust.minimal_distance = 0;
    thrust.maximal_distance = 100;
    thrust.initial_angle = 0;
    thrust.final_angle = 180;
    thrust.rotation_angle = 90;
    thrust.repulsion = 100;
    thrust.cutting = 100;
    profile_manager.hth_weapons.push(weapon);
    profile_manager
        .characters
        .push(crate::profiles::CharacterProfile {
            hth_weapon_id: 1,
            ..crate::profiles::CharacterProfile::default()
        });
    profile_manager
        .soldiers
        .push(crate::profiles::SoldierProfile {
            hth_weapon_id: 1,
            ..crate::profiles::SoldierProfile::default()
        });
    LevelAssets {
        profile_manager: std::sync::Arc::new(profile_manager),
        ..LevelAssets::default()
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn determinism_gate_melee_push_strike() {
    use crate::weapons::SwordStrike;

    let mut engine = det_engine();
    let attacker = engine.add_test_entity(
        TestActor::pc(Posture::Upright)
            .at(WorldPoint3D::new(0.0, 100.0, 0.0))
            .life_points(50)
            .pc_profile(0)
            .campaign_description(0)
            .build(),
    );
    let mut victims = Vec::new();
    for pos in [
        WorldPoint3D::new(0.0, 80.0, 0.0),
        WorldPoint3D::new(0.0, 60.0, 0.0),
    ] {
        let victim = engine.add_test_entity(
            TestActor::soldier(Posture::Upright)
                .camp(Camp::Lacklandists)
                .enemy_ai(Default::default())
                .at(pos)
                .life_points(50)
                .build(),
        );
        engine
            .ent_mut(victim)
            .position_iface_mut()
            .set_move_box(MoveBox::from_corners(
                MapVec::new(-5.0, -5.0),
                MapVec::new(5.0, 5.0),
            ));
        victims.push(victim);
    }
    for &victim in &victims {
        bind_generic_sprite(&mut engine, victim);
    }

    let assets = push_aside_assets();
    let selected = install_melee_order(&mut engine, attacker, victims[0], SwordStrike::D);
    let sim = crate::sim_rng::test_context();
    assert_eq!(
        engine.tick_nonstraight_melee_for(TickCtx::new(&sim, &assets), attacker, selected),
        Some(crate::sprite::MotionState::Done),
        "push strike execution must reach its DONE collector (push_strike_basis)"
    );
    // The DONE collector queues ReceiveSwordDamage elements; life drops
    // only when those elements execute during the hourglass ticks below.
    let queued: Vec<EntityId> = engine
        .orders
        .sequence_manager
        .sequences_iter()
        .flat_map(|sequence| sequence.elements.iter())
        .filter(|element| element.command == Command::ReceiveSwordDamage)
        .filter_map(|element| element.owner)
        .collect();
    assert!(
        queued.contains(&victims[0]),
        "push strike (push_strike_basis) must queue damage for the first victim, queued={queued:?}"
    );

    let chain = record_chain(&mut engine, &assets);
    let life_after = engine.npc(victims[0]).life_points;
    assert!(
        life_after < 50,
        "queued push damage must execute during the hourglass chain, life={life_after}"
    );
    assert_chain("melee_push_strike", &chain, &GOLDEN_MELEE_PUSH);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn determinism_gate_bow_shot_elevation() {
    use crate::bow_shot::{SpawnArrowParams, spawn_arrow};
    use crate::entity_id::SoldierId;

    let mut engine = det_engine();
    let index = install_square_sector(&mut engine);
    let handle = sector_handle(index);

    let shooter = engine.add_test_entity(make_test_pc(Posture::Upright));
    place_actor(
        &mut engine,
        shooter,
        WorldPoint3D::new(0.0, 0.0, 25.0),
        handle,
        index,
        4,
    );
    let target = engine.add_test_entity(make_test_soldier(Posture::Upright));
    place_actor(
        &mut engine,
        target,
        WorldPoint3D::new(800.0, 0.0, 0.0),
        handle,
        index,
        12,
    );
    assert_eq!(target, EntityId::Soldier(SoldierId(1)));

    // Rising then falling trajectory: `acos` elevation is exercised with
    // both signs of vertical pitch while the arrow flies.
    let zs = [25.0, 45.0, 65.0, 80.0, 85.0, 75.0, 55.0, 35.0, 25.0];
    let trajectory: Vec<TrajectoryPoint> = zs
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, &z)| TrajectoryPoint {
            position: WorldPoint3D::new(i as f32 * 100.0, 0.0, z),
            time: (i as u16) * 6,
        })
        .collect();
    let arrow = spawn_arrow(SpawnArrowParams {
        shooter,
        bow_point: WorldPoint3D::new(0.0, 0.0, 25.0),
        trajectory_origin: MapPoint::new(0.0, 0.0),
        target,
        target_pos: MapPoint::new(800.0, 0.0),
        trajectory,
        damage: 10,
        layer: 0,
        lands_in_hole: false,
        terminal_solid_impact: false,
        initial_velocity: WorldVec3D::new(100.0 / 6.0, 0.0, 20.0 / 6.0),
    });
    let arrow_id = engine.add_test_entity(arrow);
    {
        let entity = engine.ent_mut(arrow_id);
        entity
            .element_data_mut()
            .set_position(WorldPoint3D::new(0.0, 0.0, 25.0));
        entity
            .element_data_mut()
            .set_position_map(MapPoint::new(0.0, 0.0));
        if let crate::element::Entity::Projectile(projectile) = entity {
            projectile.projectile.trajectory_origin_layer =
                crate::position_interface::Layer::new(0);
        }
    }

    let assets = complete_assets(&mut engine, handle, index, &[shooter, target]);
    let mut saw_elevation = false;
    let chain = record_chain_with(&mut engine, &assets, |engine| {
        if let Some(crate::element::Entity::Projectile(projectile)) = engine.get_entity(arrow_id)
            && projectile.projectile.last_orientation_azimuth != 0
        {
            saw_elevation = true;
        }
    });
    assert!(saw_elevation, "arrow acos orientation never elevated");
    assert_chain("bow_shot_elevation", &chain, &GOLDEN_BOW_SHOT);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn determinism_gate_drunk_vision_cone() {
    let mut engine = det_engine();
    let index = install_square_sector(&mut engine);
    let handle = sector_handle(index);

    let soldier = engine.add_test_entity(make_test_ai_soldier(Camp::Lacklandists));
    place_actor(
        &mut engine,
        soldier,
        WorldPoint3D::new(400.0, 400.0, 0.0),
        handle,
        index,
        2,
    );
    engine.enemy_mut(soldier).base.blood_alcohol = 80;

    let pc = engine.add_test_entity(make_test_pc(Posture::Upright));
    place_actor(
        &mut engine,
        pc,
        WorldPoint3D::new(520.0, 460.0, 0.0),
        handle,
        index,
        8,
    );

    let assets = complete_assets(&mut engine, handle, index, &[soldier, pc]);
    engine.enter_ai_think_frame(soldier);

    let chain = record_chain(&mut engine, &assets);
    let iterators = engine.npc(soldier).drunken_cone_iterators;
    assert!(
        iterators.iter().any(|&v| v != 0.0),
        "drunken cone refresh never advanced its iterators: {iterators:?}"
    );
    assert_chain("drunk_vision_cone", &chain, &GOLDEN_DRUNK_VISION);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn determinism_gate_fog_of_war_circles() {
    let mut engine = det_engine();
    let index = install_square_sector(&mut engine);
    let handle = sector_handle(index);

    let pc = engine.add_test_entity(make_test_pc(Posture::Upright));
    place_actor(
        &mut engine,
        pc,
        WorldPoint3D::new(500.0, 500.0, 0.0),
        handle,
        index,
        5,
    );
    {
        let entity = engine.ent_mut(pc);
        if let crate::element::Entity::Pc(data) = entity {
            data.pc.playable = true;
            data.pc.cached_camp = Camp::Royalists;
        }
    }
    let soldier = engine.add_test_entity(make_test_ai_soldier(Camp::Lacklandists));
    place_actor(
        &mut engine,
        soldier,
        WorldPoint3D::new(650.0, 540.0, 0.0),
        handle,
        index,
        11,
    );

    let assets = complete_assets(&mut engine, handle, index, &[pc, soldier]);
    engine.control.sim_config.fog_of_war = true;
    engine.feedback.cutscene_camera.level_size = MapSize::new(1000.0, 1000.0);

    let chain = record_chain(&mut engine, &assets);
    assert!(
        engine.players.fog_of_war.is_initialized(),
        "fog scenario never initialized fog state"
    );
    assert!(
        !engine.players.fog_of_war.visible_region().is_empty(),
        "fog scenario never computed a visible region (circles)"
    );
    assert_chain("fog_of_war_circles", &chain, &GOLDEN_FOG);
}
