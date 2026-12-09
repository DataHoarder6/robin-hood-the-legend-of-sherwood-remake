//! Frozen v25 descriptor with exported engine picture metadata. Do not update when rearranging runtime
//! representations; a deliberate format change must introduce a new version.
//! v25 carries the same `LoadedLevel` layout as mission v16 (staged soldiers,
//! prepared door approaches, typed reinforcement points, tactic reinforcement
//! budgets) because the datadir's `levels` map embeds it. The magic and version
//! below pin that layout.
use super::v16_contract::{
    FrozenRawDoor, FrozenRawReinforcementPoint, FrozenRawSoldier, FrozenRawTacticData,
};
use super::*;
use robin_engine_types::diplomacy::DiplomacyDefinition;
use robin_engine_types::human_control::{CombatStance, CommandInterface, MissionRole};
use robin_level_data::level_data::{
    AmbienceScheduleCue, BeamMe, LevelFormat, LoadedMission, LoadedProtoLevel, MissionElementChunk,
    MissionElementGroup, MissionGridChunk, MissionHeader, RawBonus, RawBuildingEntry,
    RawBuildingTenants, RawCivilian, RawDoor, RawHikingPath, RawMobileElement, RawPatch,
    RawPcRescue, RawReinforcementBudget, RawReinforcementPoint, RawScriptObjects, RawScroll,
    RawSoldier, RawTacticData, RawTarget, ReinforcementEntryKind, SectorPolygon,
    TimedMissionDefinition,
};

#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
struct FrozenShippingV25 {
    pub profiles: Option<ProfileManager>,
    pub res_files: std::collections::BTreeMap<String, ResourceManager>,
    pub pak_files: std::collections::BTreeMap<String, Vec<EncodedPicture>>,
    pub red_files: std::collections::BTreeMap<String, LevelDescriptors>,
    /// Keyed by mission base name (no extension), e.g. `"Dem_Lei_MP"`.
    pub levels: std::collections::BTreeMap<String, FrozenLoadedLevel>,
    pub scripts: std::collections::BTreeMap<String, ScbFile>,
    /// Keyed by the full relative path `Characters/<name>.rhs`.
    pub rhs_files: std::collections::BTreeMap<String, RhsData>,
    /// Packed sprite pool. See [`ShippingSpriteBank`].
    pub sprite_bank: Option<ShippingSpriteBank>,
    /// Terrain bitmaps and other not-yet-parsed binary blobs, keyed by
    /// relative path (e.g. `Levels/Day/leicester.map`).
    pub raw: std::collections::BTreeMap<String, Vec<u8>>,
    /// Source-authoritative durations for boot audio stored in `raw`.
    pub audio_durations_ms: BTreeMap<String, u32>,
    /// Standalone browser audio, keyed by the normalized logical Opus path
    /// (for example `sounds/snd_001.opus`). The encoded bytes intentionally do
    /// not live in this bitcode manifest or any mission payload.
    pub audio_assets: BTreeMap<String, ShippingAudioAsset>,
    /// Independently compressed payload to fetch before starting each mission.
    pub missions: BTreeMap<String, ShippingMissionRef>,
    /// Content-addressed RHS payloads required when a character profile can
    /// participate in the selected mission. Keys are stable CPF character
    /// profile indices; values include that exact physical character RHS and
    /// the object/projectile RHS files enabled by its actions.
    pub character_rhs_files: BTreeMap<u32, Vec<String>>,
    /// Content-addressed localized voice payloads for each CPF character
    /// profile. Runtime party/reinforcement selection uses the same profile
    /// closure as `character_rhs_files`, avoiding every PC voice in every
    /// mission reference.
    pub character_audio_files: BTreeMap<u32, Vec<String>>,
    /// Exclamation profile id corresponding to each CPF character profile.
    pub character_exclamation_ids: BTreeMap<u32, u32>,
    /// Authored soldier/civilian/required/rescue exclamation ids for each
    /// mission. Dynamic party ids are unioned at the mission-load boundary.
    pub mission_exclamation_ids: BTreeMap<String, Vec<u32>>,
    /// Conservative RHS closure used only when constructing a mission around
    /// an already-decoded saved world. Saved entities may contain object types
    /// that are neither authored by the destination mission nor implied by its
    /// current party, so save launches must not silently omit their masters.
    pub saved_world_rhs_files: Vec<String>,
    /// Language packs keyed by canonical BCP-47 locale (`"en-US"`,
    /// `"de-DE"`, ...). Windows' invariant LCID 2047 is represented as
    /// `"und"`; its legacy `"2047"` and `"neutral"` names remain accepted
    /// aliases but are not promoted to a made-up language identity.
    #[serde(default)]
    pub locales: BTreeMap<String, ShippingLocale>,
}

/// A `LoadedLevel` with its mission part mirrored field by field. The proto
/// part stays live: a complete mirror of the level graph is not
/// hand-maintainable and the records that drifted (soldiers, doors,
/// reinforcement points, tactic data) are named by the `FrozenRaw*` mirrors.
#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
struct FrozenLoadedLevel {
    pub proto: LoadedProtoLevel,
    pub mission: FrozenLoadedMission,
    #[serde(default)]
    pub diplomacy: Option<DiplomacyDefinition>,
}

impl From<&LoadedLevel> for FrozenLoadedLevel {
    fn from(value: &LoadedLevel) -> Self {
        Self {
            proto: value.proto.clone(),
            mission: FrozenLoadedMission::from(&value.mission),
            diplomacy: value.diplomacy.clone(),
        }
    }
}

/// `LoadedMission`'s own field list, with the drifted records routed through
/// the v16 mirrors. A field added, removed or renamed here fails to compile or
/// changes the encoding, so the equality test below catches it.
#[derive(Debug, Serialize, Deserialize, bitcode::Encode)]
struct FrozenLoadedMission {
    pub format: LevelFormat,
    pub record_names: std::collections::BTreeMap<String, Vec<String>>,
    pub reserve_null_ai_handle: bool,
    pub authored_spawn_roster: bool,
    pub header: MissionHeader,
    pub grid_chunk_order: Vec<MissionGridChunk>,
    pub element_chunk_order: Vec<MissionElementChunk>,
    pub element_group_order: Vec<MissionElementGroup>,
    pub beam_mes: Vec<BeamMe>,
    pub soldiers: Vec<FrozenRawSoldier>,
    pub civilians: Vec<RawCivilian>,
    pub targets: Vec<RawTarget>,
    pub bonuses: Vec<RawBonus>,
    pub pcs_to_rescue: Vec<RawPcRescue>,
    pub scrolls: Vec<RawScroll>,
    pub mission_patches: Vec<RawPatch>,
    pub building_tenants: Vec<RawBuildingTenants>,
    pub script_objects: Option<RawScriptObjects>,
    pub hiking_paths: Vec<RawHikingPath>,
    pub mobile_elements: Vec<RawMobileElement>,
    pub tactic_data: Option<FrozenRawTacticData>,
    pub timed_mission: Option<TimedMissionDefinition>,
    pub ambience_schedule: Vec<AmbienceScheduleCue>,
}

impl From<&LoadedMission> for FrozenLoadedMission {
    fn from(value: &LoadedMission) -> Self {
        Self {
            format: value.format,
            record_names: value.record_names.clone(),
            reserve_null_ai_handle: value.reserve_null_ai_handle,
            authored_spawn_roster: value.authored_spawn_roster,
            header: value.header.clone(),
            grid_chunk_order: value.grid_chunk_order.clone(),
            element_chunk_order: value.element_chunk_order.clone(),
            element_group_order: value.element_group_order.clone(),
            beam_mes: value.beam_mes.clone(),
            soldiers: value.soldiers.iter().map(FrozenRawSoldier::from).collect(),
            civilians: value.civilians.clone(),
            targets: value.targets.clone(),
            bonuses: value.bonuses.clone(),
            pcs_to_rescue: value.pcs_to_rescue.clone(),
            scrolls: value.scrolls.clone(),
            mission_patches: value.mission_patches.clone(),
            building_tenants: value.building_tenants.clone(),
            script_objects: value.script_objects.clone(),
            hiking_paths: value.hiking_paths.clone(),
            mobile_elements: value.mobile_elements.clone(),
            tactic_data: value.tactic_data.as_ref().map(FrozenRawTacticData::from),
            timed_mission: value.timed_mission.clone(),
            ambience_schedule: value.ambience_schedule.clone(),
        }
    }
}

fn frozen_soldier() -> RawSoldier {
    RawSoldier {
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
    }
}

fn frozen_door() -> RawDoor {
    RawDoor {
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
    }
}

fn frozen_reinforcement_point() -> RawReinforcementPoint {
    RawReinforcementPoint {
        kind: ReinforcementEntryKind::default(),
        target: Some((3, 4)),
        x: 5,
        y: 6,
        direction: 7,
        action: 8,
        obstacle_index: 9,
        sector: 10,
        layer: 11,
    }
}

fn frozen_tactic_data() -> RawTacticData {
    RawTacticData {
        reinforcement_points: vec![frozen_reinforcement_point()],
        reinforcement_budget: RawReinforcementBudget::default(),
        ambush_points: vec![],
        seek_points: vec![],
        archery_sectors: vec![],
    }
}

#[test]
fn v25_wire_and_json_match_frozen_descriptor_with_runtime_state() {
    let mut datadir = ShippingDatadir::from_payload(ShippingDatadirPayload {
        profiles: Some(ProfileManager::default()),
        ..Default::default()
    });
    let mut level = LoadedLevel::empty();
    level.mission.soldiers.push(frozen_soldier());
    level.mission.tactic_data = Some(frozen_tactic_data());
    level
        .proto
        .buildings
        .push(RawBuildingEntry::StandaloneDoors {
            doors: vec![frozen_door()],
        });
    level
        .mission
        .record_names
        .insert("soldiers".into(), vec!["Guard".into()]);
    datadir.levels.insert("fixture".into(), level);
    datadir
        .res_files
        .insert("fixture.res".into(), ResourceManager::new());
    let installation = datadir.installation_id();
    assert_eq!(installation, datadir.installation_id());
    assert_ne!(installation, ShippingDatadir::default().installation_id());
    datadir
        .raw
        .insert("text/fixture.dat".into(), vec![1, 2, 3, 4]);
    datadir
        .audio_durations_ms
        .insert("sounds/example.wav".into(), 137);
    datadir.character_exclamation_ids.insert(7, 19);
    datadir
        .mission_exclamation_ids
        .insert("fixture".into(), vec![1, 2]);
    datadir.saved_world_rhs_files.push("rhs/fixture.bin".into());
    datadir
        .locales
        .insert("en-US".into(), ShippingLocale::default());
    let frozen: FrozenShippingV25 =
        serde_json::from_value(serde_json::to_value(&datadir).unwrap()).unwrap();
    // The mirror must encode exactly like the live payload it mirrors; a
    // drifted record changes one side of this equality.
    let expected = bitcode::encode(&frozen);
    let before = encode_native(&datadir);
    assert_eq!(&before[..8], b"RHDDNA25");
    assert_eq!(&before[8..12], &25u32.to_le_bytes());
    assert_eq!(&before[12..], expected);
    datadir.set_remote_base_url("https://invalid.example/assets".into());
    datadir.runtime.source_dir = Some(PathBuf::from("/example"));
    datadir
        .runtime
        .preloaded_files
        .write()
        .unwrap()
        .insert("staged".into(), Arc::new(vec![9]));
    assert_eq!(encode_native(&datadir), before);
    let decoded = decode_native(&before).unwrap();
    // Decoding enforces the shipping resource invariant (no persisted
    // recovery), so a manager serialized with recovery enabled decodes with it
    // disabled. The wire bytes above are unchanged.
    let mut expected_json = serde_json::to_value(frozen).unwrap();
    expected_json["res_files"]["fixture.res"]["recovery_disabled"] = true.into();
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected_json);
}

/// The mirror's record fields must equal the v16 frozen mirrors exactly, so
/// drift in a nested mission record is reported here as well as at the
/// mission contract.
#[test]
fn v25_mission_records_match_the_v16_mirrors() {
    assert_eq!(
        bitcode::encode(&frozen_soldier()),
        bitcode::encode(&FrozenRawSoldier::from(&frozen_soldier()))
    );
    assert_eq!(
        bitcode::encode(&frozen_door()),
        bitcode::encode(&FrozenRawDoor::from(&frozen_door()))
    );
    assert_eq!(
        bitcode::encode(&frozen_reinforcement_point()),
        bitcode::encode(&FrozenRawReinforcementPoint::from(
            &frozen_reinforcement_point()
        ))
    );
    assert_eq!(
        bitcode::encode(&frozen_tactic_data()),
        bitcode::encode(&FrozenRawTacticData::from(&frozen_tactic_data()))
    );
}
