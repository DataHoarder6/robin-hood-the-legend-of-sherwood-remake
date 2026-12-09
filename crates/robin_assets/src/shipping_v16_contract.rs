//! Frozen v16 layout: runtime preparation must never change serialized field order.
//! v16 is the first mission version whose header matches the layout the v15-era
//! nested mission records actually encode: fields were added to `RawSoldier`,
//! `RawDoor`, `RawReinforcementPoint` and `RawTacticData` after v15 was declared
//! (issue #131), so v15 payloads no longer decode.
//!
//! A layout change is never fixed by extending a mirror. Bump
//! `SHIPPING_MISSION_VERSION`, regenerate the mission parts, and only then give
//! the new version's contract the new fields. `FrozenMissionV16` pins the
//! payload's own field list; the `FrozenRaw*` mirrors below spell out the
//! mission record types field by field, because a mirror that merely names a
//! live type follows that type when it drifts and can never catch it. The
//! deeper engine types stay live: a complete mirror of the level graph is not
//! hand-maintainable and would need a generated fixture.
use super::*;
use robin_engine_types::human_control::{CombatStance, CommandInterface, MissionRole};
use robin_level_data::level_data::{
    PassageStateRequirement, RawAmbushPoint, RawArcherySector, RawDoor, RawReinforcementBudget,
    RawReinforcementPoint, RawSeekPoint, RawSoldier, RawTacticData, ReinforcementEntryKind,
    SectorPolygon,
};
use robin_level_data::physical_stair::PhysicalStairDoor;

#[test]
fn aggregate_budget_rejects_small_parts_forming_an_oversized_bank() {
    let sprite = ShippingSprite {
        width: 1024,
        height: 1024,
        dictionary_index: UNMAPPED_DICT,
        packed_data: Arc::new(vec![]),
        raster: None,
    };
    let mut bank = ShippingSpriteBank {
        signature: 1,
        dictionaries: vec![],
        sprite_count: 513,
        sprites: (0..513).map(|id| (id, sprite.clone())).collect(),
        vq_chunks: vec![],
        rle_jxl_chunks: vec![],
    };
    assert!(
        bank.validate_resident_budget()
            .unwrap_err()
            .to_string()
            .contains("resident bytes")
    );
    bank.sprites.truncate(1);
    bank.validate_resident_budget().unwrap();
    bank.sprite_count = u32::MAX;
    assert!(bank.validate_resident_budget().is_err());
}

#[derive(Default, Debug, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
#[serde(deny_unknown_fields)]
struct FrozenMissionV16 {
    pub levels: BTreeMap<String, LoadedLevel>,
    pub scripts: BTreeMap<String, ScbFile>,
    pub rhs_files: BTreeMap<String, RhsData>,
    pub sprite_bank: Option<ShippingSpriteBank>,
    pub raw: BTreeMap<String, Vec<u8>>,
    /// Exact durations from the source assets, keyed like `raw`.
    ///
    /// Web shipping may transcode WAV/Vorbis to Opus. Simulation timing must
    /// continue to use the authoritative source duration rather than codec
    /// delay, resampling, or a browser decoder's rounded duration.
    pub audio_durations_ms: BTreeMap<String, u32>,
}

#[test]
fn v16_payload_matches_frozen_wire_and_preparation_is_consuming() {
    let mut payload = ShippingMissionPayload::default();
    let mut level = LoadedLevel::empty();
    level.proto.motion_data = Some(robin_level_data::level_data::RawMotionData {
        legacy_navigation: true,
        layers: vec![],
        graph_bytes: vec![],
    });
    level
        .mission
        .record_names
        .insert("soldiers".into(), vec!["Guard".into()]);
    payload.levels.insert("fixture".into(), level);
    payload.scripts.insert(
        "fixture".into(),
        ScbFile {
            version: 1.0,
            classes: vec![],
        },
    );
    payload.rhs_files.insert(
        "characters/fixture.rhs".into(),
        RhsData {
            signature: 17,
            profiles: vec![],
        },
    );
    payload.sprite_bank = Some(ShippingSpriteBank {
        signature: 17,
        dictionaries: vec![],
        sprite_count: 0,
        sprites: vec![],
        vq_chunks: vec![],
        rle_jxl_chunks: vec![],
    });
    payload.raw.insert("maps/example.map".into(), vec![7, 4, 9]);
    payload
        .audio_durations_ms
        .insert("sounds/example.wav".into(), 193);
    let mission = ShippingMission::from_payload(payload);
    let frozen: FrozenMissionV16 =
        serde_json::from_value(serde_json::to_value(&mission).unwrap()).unwrap();
    let encoded = encode_mission_native(&mission);
    assert_eq!(&encoded[..8], &SHIPPING_MISSION_MAGIC);
    assert_eq!(&encoded[..8], b"RHMISN16");
    assert_eq!(&encoded[8..12], &16u32.to_le_bytes());
    assert_eq!(&encoded[12..], bitcode::encode(&frozen));
    let compressed = zstd_compress_with_window(&encoded, 30).unwrap();
    let decoded = decode_mission_compressed(&compressed).unwrap();
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(&frozen).unwrap()
    );
    let prepared = decoded.prepare("fixture").unwrap();
    assert!(prepared.mission.payload.raw.is_empty());
    assert_eq!(
        prepared.mission.raw_asset("maps/example.map"),
        Some([7, 4, 9].as_slice())
    );
    assert!(
        ShippingMission::default()
            .merge_part(prepared.mission)
            .is_err()
    );
}

#[test]
fn v15_payload_is_rejected_with_its_version_named() {
    let mut stale = encode_mission_native(&ShippingMission::default());
    stale[..8].copy_from_slice(b"RHMISN15");
    stale[8..12].copy_from_slice(&15u32.to_le_bytes());
    let compressed = zstd_compress_with_window(&stale, 30).unwrap();
    let error = decode_mission_compressed(&compressed)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unsupported shipping mission version 15"),
        "{error}"
    );
    assert!(error.contains("expected 16"), "{error}");
}

/// The v15-era mission record types, mirrored field by field. `From` maps
/// every live field explicitly: a renamed or removed field fails to compile,
/// and an added field changes the live encoding while the mirror keeps the
/// old one, so the equality test below fails.
#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
pub(super) struct FrozenRawSoldier {
    position_x: u16,
    position_y: u16,
    direction: u32,
    action: u32,
    obstacle_index: u16,
    sector: u16,
    layer: u16,
    material: u32,
    profile_number: u32,
    profile_id: Option<String>,
    allegiance: Option<u16>,
    command_interface: CommandInterface,
    mission_role: MissionRole,
    combat_stance: CombatStance,
    revealed: bool,
    staged: bool,
    tower_guard: bool,
    company_number: u32,
    drunk_level: u32,
    money: u32,
    subordinate_ids: Vec<u16>,
    path_id: u16,
    alert_path_id: u16,
    script_class: Option<String>,
}

impl From<&RawSoldier> for FrozenRawSoldier {
    fn from(value: &RawSoldier) -> Self {
        Self {
            position_x: value.position_x,
            position_y: value.position_y,
            direction: value.direction,
            action: value.action,
            obstacle_index: value.obstacle_index,
            sector: value.sector,
            layer: value.layer,
            material: value.material,
            profile_number: value.profile_number,
            profile_id: value.profile_id.clone(),
            allegiance: value.allegiance,
            command_interface: value.command_interface,
            mission_role: value.mission_role,
            combat_stance: value.combat_stance,
            revealed: value.revealed,
            staged: value.staged,
            tower_guard: value.tower_guard,
            company_number: value.company_number,
            drunk_level: value.drunk_level,
            money: value.money,
            subordinate_ids: value.subordinate_ids.clone(),
            path_id: value.path_id,
            alert_path_id: value.alert_path_id,
            script_class: value.script_class.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
pub(super) struct FrozenRawDoor {
    approach_prepared: bool,
    passage_states: Vec<PassageStateRequirement>,
    world_endpoints: Option<PhysicalStairDoor>,
    door_type: u8,
    active: bool,
    locked_pc: bool,
    unlockable: bool,
    locked_npc_villain: bool,
    locked_npc_civilian: bool,
    locked_pc_after_patch: bool,
    unlockable_after_patch: bool,
    locked_npc_villain_after_patch: bool,
    locked_npc_civilian_after_patch: bool,
    door_sector: SectorPolygon,
    point_out: (i16, i16),
    sector_out: u16,
    layer_out: u16,
    point_mid: (i16, i16),
    point_in: (i16, i16),
    sector_in: u16,
    layer_in: u16,
}

impl From<&RawDoor> for FrozenRawDoor {
    fn from(value: &RawDoor) -> Self {
        Self {
            approach_prepared: value.approach_prepared,
            passage_states: value.passage_states.clone(),
            world_endpoints: value.world_endpoints.clone(),
            door_type: value.door_type,
            active: value.active,
            locked_pc: value.locked_pc,
            unlockable: value.unlockable,
            locked_npc_villain: value.locked_npc_villain,
            locked_npc_civilian: value.locked_npc_civilian,
            locked_pc_after_patch: value.locked_pc_after_patch,
            unlockable_after_patch: value.unlockable_after_patch,
            locked_npc_villain_after_patch: value.locked_npc_villain_after_patch,
            locked_npc_civilian_after_patch: value.locked_npc_civilian_after_patch,
            door_sector: value.door_sector.clone(),
            point_out: value.point_out,
            sector_out: value.sector_out,
            layer_out: value.layer_out,
            point_mid: value.point_mid,
            point_in: value.point_in,
            sector_in: value.sector_in,
            layer_in: value.layer_in,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
pub(super) struct FrozenRawReinforcementPoint {
    kind: ReinforcementEntryKind,
    target: Option<(i16, i16)>,
    x: i16,
    y: i16,
    direction: u32,
    action: u32,
    obstacle_index: u16,
    sector: u16,
    layer: u16,
}

impl From<&RawReinforcementPoint> for FrozenRawReinforcementPoint {
    fn from(value: &RawReinforcementPoint) -> Self {
        Self {
            kind: value.kind,
            target: value.target,
            x: value.x,
            y: value.y,
            direction: value.direction,
            action: value.action,
            obstacle_index: value.obstacle_index,
            sector: value.sector,
            layer: value.layer,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
pub(super) struct FrozenRawTacticData {
    reinforcement_points: Vec<FrozenRawReinforcementPoint>,
    reinforcement_budget: RawReinforcementBudget,
    ambush_points: Vec<RawAmbushPoint>,
    seek_points: Vec<RawSeekPoint>,
    archery_sectors: Vec<RawArcherySector>,
}

impl From<&RawTacticData> for FrozenRawTacticData {
    fn from(value: &RawTacticData) -> Self {
        Self {
            reinforcement_points: value
                .reinforcement_points
                .iter()
                .map(FrozenRawReinforcementPoint::from)
                .collect(),
            reinforcement_budget: value.reinforcement_budget,
            ambush_points: value.ambush_points.clone(),
            seek_points: value.seek_points.clone(),
            archery_sectors: value.archery_sectors.clone(),
        }
    }
}

#[test]
fn v16_mission_record_mirrors_match_the_live_layout() {
    let reinforcement_point = RawReinforcementPoint {
        kind: ReinforcementEntryKind::default(),
        target: Some((3, 4)),
        x: 5,
        y: 6,
        direction: 7,
        action: 8,
        obstacle_index: 9,
        sector: 10,
        layer: 11,
    };
    let soldier = RawSoldier {
        position_x: 7,
        position_y: 9,
        direction: 11,
        action: 13,
        obstacle_index: 17,
        sector: 19,
        layer: 23,
        material: 29,
        profile_number: 31,
        profile_id: Some("Archer".into()),
        allegiance: Some(37),
        command_interface: CommandInterface::default(),
        mission_role: MissionRole::default(),
        combat_stance: CombatStance::default(),
        revealed: true,
        staged: true,
        tower_guard: false,
        company_number: 41,
        drunk_level: 43,
        money: 47,
        subordinate_ids: vec![2, 3],
        path_id: 53,
        alert_path_id: 59,
        script_class: Some("Guard".into()),
    };
    let door = RawDoor {
        approach_prepared: true,
        passage_states: vec![],
        world_endpoints: None,
        door_type: 3,
        active: true,
        locked_pc: false,
        unlockable: true,
        locked_npc_villain: false,
        locked_npc_civilian: true,
        locked_pc_after_patch: false,
        unlockable_after_patch: true,
        locked_npc_villain_after_patch: false,
        locked_npc_civilian_after_patch: true,
        door_sector: SectorPolygon::default(),
        point_out: (1, 2),
        sector_out: 3,
        layer_out: 4,
        point_mid: (5, 6),
        point_in: (7, 8),
        sector_in: 9,
        layer_in: 10,
    };
    let tactic_data = RawTacticData {
        reinforcement_points: vec![reinforcement_point.clone()],
        reinforcement_budget: RawReinforcementBudget::default(),
        ambush_points: vec![],
        seek_points: vec![],
        archery_sectors: vec![],
    };

    assert_eq!(
        bitcode::encode(&soldier),
        bitcode::encode(&FrozenRawSoldier::from(&soldier))
    );
    assert_eq!(
        bitcode::encode(&door),
        bitcode::encode(&FrozenRawDoor::from(&door))
    );
    assert_eq!(
        bitcode::encode(&reinforcement_point),
        bitcode::encode(&FrozenRawReinforcementPoint::from(&reinforcement_point))
    );
    assert_eq!(
        bitcode::encode(&tactic_data),
        bitcode::encode(&FrozenRawTacticData::from(&tactic_data))
    );
}
