use super::*;

pub(crate) fn ai_position_to_point_3d(
    fast_grid: &crate::fast_find_grid::FastFindGrid,
    obstacles: crate::sight_obstacle::ObstacleList<'_>,
    position: Position,
) -> crate::coordinates::WorldPoint3D {
    let z = match position.sector {
        None => 0.0,
        Some(handle) => {
            let sector_number = crate::sector::SectorNumber::new(handle.get() as i16);
            // Navigation requires an exact sector reference here. Schema-16 NPC
            // session-boundary transients predate exact arena identities,
            // though, and can restore number-only seek positions. Recover
            // that omitted pointer from the position, layer, and authored
            // polygons rather than consulting the lossy public-number map:
            // shipped levels may contain duplicate public sector numbers.
            let grid_idx = handle.arena_index().map(usize::from).or_else(|| {
                    let point = MapPoint::new(position.x, position.y);
                    let candidates = fast_grid
                        .level
                        .sectors
                        .iter()
                        .enumerate()
                        .filter(|(_, sector)| sector.sector_number == sector_number)
                        .collect::<Vec<_>>();
                    let matches = candidates
                        .iter()
                        .copied()
                        .filter(|(_, sector)| {
                            sector.layer == position.level && sector.contains_point(point)
                        })
                        .collect::<Vec<_>>();
                    match matches.as_slice() {
                        [(index, _)] => Some(*index),
                        [] => {
                            let same_layer = candidates
                                .iter()
                                .copied()
                                .filter(|(_, sector)| sector.layer == position.level)
                                .collect::<Vec<_>>();
                            match (same_layer.as_slice(), candidates.as_slice()) {
                                ([(index, _)], _) | (_, [(index, _)]) => Some(*index),
                                ([], []) => None,
                                _ => panic!(
                                    "AI position sector {sector_number} layer {} at ({}, {}) is ambiguous in the exact arena",
                                    position.level, position.x, position.y
                                ),
                            }
                        }
                        _ => panic!(
                            "AI position sector {sector_number} layer {} at ({}, {}) has multiple containing exact sectors",
                            position.level, position.x, position.y
                        ),
                    }
                });
            let grid_sector = grid_idx.and_then(|idx| fast_grid.level.sectors.get(idx));
            let is_motion = grid_sector.is_some_and(|sector| sector.sector_type.is_motion());
            if grid_idx.is_some() && !is_motion {
                panic!(
                    "position_to_point_3d: sector {} is not a motion sector",
                    handle.get()
                );
            }

            // Building motion sectors have no projection area of their
            // own. Position conversion walks the sector's gates
            // in order, finds the first door whose inside point is within
            // maximum norm < 20, and samples the outside sector at the exit point.
            let (projection_sector, projection_layer, point) =
                if grid_sector.is_some_and(|sector| sector.sector_type.is_building()) {
                    let sector = grid_sector.expect("building sector disappeared");
                    let door = sector
                        .gate_indices
                        .iter()
                        .filter_map(|index| {
                            fast_grid
                                .level
                                .door_projection_infos
                                .get(usize::from(*index))
                        })
                        .find(|door| {
                            (door.point_in.x - position.x)
                                .abs()
                                .max((door.point_in.y - position.y).abs())
                                < 20.0
                        })
                        .unwrap_or_else(|| {
                            panic!(
                            "position_to_point_3d: building sector {} has no door near ({}, {})",
                            handle.get(),
                            position.x,
                            position.y
                        )
                        });
                    (
                        crate::position_interface::SectorHandle::from_number(door.sector_out)
                            .with_arena_index(door.sector_out_index.unwrap_or_else(|| {
                                panic!("building exit door has no outside sector arena identity")
                            })),
                        door.layer_out,
                        door.point_out,
                    )
                } else {
                    (
                        grid_idx.map_or(handle, |index| {
                            handle.with_arena_index(
                                crate::fast_find_grid::SectorIndex::new(index as u32)
                                    .expect("AI projection sector index exceeds the arena range"),
                            )
                        }),
                        position.level,
                        MapPoint::new(position.x, position.y),
                    )
                };
            let projection_layer = crate::position_interface::Layer::new(projection_layer)
                .expect("AI projection lookup cannot use absent layer");
            let projection = crate::sight_obstacle::ProjectionAreaRef {
                layer: projection_layer,
                sector: projection_sector
                    .arena_index()
                    .unwrap_or_else(|| panic!("AI projection lookup lacks exact sector identity")),
            };
            let mut best: Option<(f32, f32)> = None;
            for (_, obstacle) in obstacles.iter_indexed() {
                if obstacle.projection_area_ref() != Some(projection)
                    || !obstacle.box_projection.contains_point(point)
                    || !obstacle.contains_point_projection(point)
                {
                    continue;
                }
                let z_max = obstacle.box_3d_max[2];
                let z = obstacle.compute_top_z_from_projection(point.x, point.y);
                match best {
                    None => best = Some((z_max, z)),
                    Some((prev_z_max, _)) if z_max > prev_z_max => best = Some((z_max, z)),
                    _ => {}
                }
            }

            best.map(|(_, z)| z).unwrap_or(0.0)
        }
    };

    crate::coordinates::WorldPoint3D {
        x: position.x,
        y: position.y + z,
        z,
    }
}

/// Resolve the entry point used when enemy approach reconsideration's final target
/// position belongs to a lift.
///
/// Original-game lift-sector initialization identifies the high and
/// low doors by minimum/maximum exit-point Y, irrespective of their authored
/// door-type tags. Enemy approach reconsideration then
/// uses the high entry only when its outside layer equals the attacker's
/// current layer; every other layer uses the low entry
/// during enemy-approach reconsideration.
///
/// The outer option distinguishes an ordinary sector from a lift. Stairs are
/// lifts, but deliberately return `Some(None)` because they suppress charging
/// without taking the ladder-entry detour.
pub(crate) fn enemy_lift_approach_for_position(
    fast_grid: &crate::fast_find_grid::FastFindGrid,
    target: Position,
    attacker_layer: Option<u16>,
) -> Option<Option<Position>> {
    let target_sector = target.sector?;
    let sector_number = target_sector.number();
    let target_has_exact_sector = matches!(
        target_sector.reference(),
        crate::position_interface::SectorReference::Exact { .. }
    );
    // Shipped levels can contain duplicate public sector numbers, so the
    // retained arena identity is authoritative and the overwritten number map
    // is never consulted. A number-only compatibility position must name
    // exactly one motion-area sector.
    let target_index = fast_grid
        .level
        .resolve_position_sector(target_sector)
        .unwrap_or_else(|error| {
            panic!("primary target sector {sector_number} does not resolve exactly: {error}")
        });
    let sector = fast_grid
        .level
        .sectors
        .get(usize::from(target_index))
        .unwrap_or_else(|| {
            panic!(
                "primary target sector {sector_number} maps to missing grid index {target_index}"
            )
        });
    if !sector.sector_type.is_lift() && sector.lift_type.is_none() {
        return None;
    }
    let lift_type = sector.lift_type.unwrap_or_else(|| {
        panic!("lift sector {sector_number} has no lift type during enemy approach")
    });
    if lift_type == crate::sector::LiftType::Stairs {
        return Some(None);
    }

    // A lift sector's own doors have the lift as `sector_in`, hence their
    // outside endpoint differs from the lift sector. Gate indices can also
    // include a door whose outside is this lift; exclude that reverse edge.
    let mut endpoints = sector.gate_indices.iter().filter_map(|index| {
        let door = fast_grid
            .level
            .door_projection_infos
            .get(usize::from(*index))
            .unwrap_or_else(|| {
                panic!(
                    "lift sector {sector_number} references missing door projection {}",
                    index.0
                )
            });
        let reverse_edge = match door.sector_out_index {
            Some(out_index) => out_index == target_index,
            None => target_sector.same_public_number(door.sector_out),
        };
        (!reverse_edge).then_some((*index, door))
    });
    let first = endpoints.next().unwrap_or_else(|| {
        panic!("non-stairs lift sector {sector_number} has no authored entry doors")
    });
    let (mut high, mut low) = (first, first);
    for endpoint in endpoints {
        if endpoint.1.point_out.y < high.1.point_out.y {
            high = endpoint;
        }
        if endpoint.1.point_out.y > low.1.point_out.y {
            low = endpoint;
        }
    }
    assert!(
        high.0 != low.0,
        "non-stairs lift sector {sector_number} has fewer than two distinct authored entry doors"
    );

    let attacker_layer = attacker_layer.unwrap_or_else(|| {
        panic!("enemy lift approach for sector {sector_number} has no live attacker layer")
    });
    let selected = if high.1.layer_out == attacker_layer {
        high.1
    } else {
        low.1
    };
    let mut selected_sector =
        crate::position_interface::SectorHandle::new(u16::from(selected.sector_out));
    match selected.sector_out_index {
        Some(index) => {
            selected_sector = selected_sector.map(|sector| sector.with_arena_index(index));
        }
        None if target_has_exact_sector => {
            panic!(
                "exact lift sector {sector_number} selected an endpoint without an exact outside sector"
            );
        }
        None => {}
    }
    Some(Some(Position {
        x: selected.point_out.x,
        y: selected.point_out.y,
        sector: selected_sector,
        level: selected.layer_out,
    }))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hiking_waypoint_identity_tests;

// ---------------------------------------------------------------------------
// ReinforcementDoorInfo — cached door data for forest retreats
// ---------------------------------------------------------------------------

/// Cached info for a reinforcement door, used by forest retreats
/// to find the nearest map exit and animate running to its exit point.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct ReinforcementDoorInfo {
    /// Inner position of the door (where the NPC walks *to*).
    pub position_in: Position,
    /// Index into the canonical interactable door array.
    pub door_index: crate::gate::DoorIndex,
    /// Outer point of the door (where the NPC exits the map).
    pub point_out: MapPoint,
    /// Mid-point of the door interior. Used by `AlertSoldiers` to
    /// compute the door-out vector for the indoor officer formation
    /// sweep.
    pub point_mid: MapPoint,
    /// Layer index of the outer (outside) end of the door. Used by
    /// indoor formation paths to place gather slots on the outside
    /// layer.
    pub layer_out: u16,
    /// Sector handle of the outer (outside) end of the door.
    pub sector_out: Option<crate::position_interface::SectorHandle>,
    /// Inner door point as raw coordinates. `position_in` already
    /// carries this with layer/sector tagging, but the raw f32 pair is
    /// convenient for the door-vector math.
    pub point_in: MapPoint,
}

/// An authored entry with no gate: the body appears beyond the map border
/// and walks to `target` inside the level. Populated at level load from the
/// non-door reinforcement points.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct OffmapEntry {
    pub kind: crate::level_data::ReinforcementEntryKind,
    /// The point beyond the border where the body appears.
    pub point_out: MapPoint,
    /// The authored point the entry faces; `direction` points inward from it.
    pub point_in: MapPoint,
    /// The in-map destination of the walk.
    pub target: MapPoint,
    pub layer: u16,
    pub sector: Option<crate::position_interface::SectorHandle>,
    pub direction: i16,
}

/// How many bodies an alarm may bring in from outside the map in one mission.
///
/// Authored from the mission's tactic data. `authorize` reserves a concurrency
/// slot; `commit` spends one lifetime slot and starts the cooldown only once a
/// summon actually succeeds. `release` frees a slot on withdrawal or on a
/// failed summon, so a transient failure can be retried without burning budget.
#[derive(
    Debug,
    Default,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct OffmapReinforcementBudget {
    pub total: u16,
    pub concurrent: u16,
    pub cooldown_ticks: u32,
    pub remaining: u16,
    pub live: u16,
    pub next_allowed_frame: u32,
}

impl OffmapReinforcementBudget {
    /// Rebuild this budget from the authored limits, keeping the restored
    /// live count, remaining book-keeping and next-allowed frame. Used only
    /// when a restored snapshot carries an all-zero budget because its save
    /// format predates the serialized budget: the authored `remaining`
    /// starts at `total` and any bodies counted live in the restored world
    /// have already spent their lifetime slots, so `remaining` is clamped
    /// at `total - live`.
    pub fn rederive_from_authored(&mut self, authored: &crate::level_data::RawReinforcementBudget) {
        let saved_live = self.live;
        let saved_next_allowed_frame = self.next_allowed_frame;
        self.total = authored.total;
        self.concurrent = authored.concurrent;
        self.cooldown_ticks = authored.cooldown_ticks;
        self.remaining = authored.total.saturating_sub(saved_live);
        self.live = saved_live;
        self.next_allowed_frame = saved_next_allowed_frame;
    }

    /// Reserve a concurrency slot if the mission still has budget, the
    /// concurrency cap allows it and the cooldown has elapsed. The lifetime
    /// slot is not spent until `commit`, so a failed summon can be retried.
    pub fn authorize(&mut self, frame: u32) -> bool {
        if self.remaining == 0 || self.live >= self.concurrent || frame < self.next_allowed_frame {
            return false;
        }
        self.live += 1;
        true
    }

    /// Commit a successful summon: spend one lifetime slot and start the
    /// cooldown so summons cannot be spammed within one alarm.
    pub fn commit(&mut self, frame: u32) {
        self.remaining -= 1;
        self.next_allowed_frame = frame.saturating_add(self.cooldown_ticks);
    }

    /// Free a reserved or live slot. Called both when a summon fails (the
    /// lifetime slot was never spent) and when a summoned body leaves the map.
    pub fn release(&mut self) {
        self.live = self.live.saturating_sub(1);
    }
}

// ---------------------------------------------------------------------------
// Global AI state
// ---------------------------------------------------------------------------

/// A building interior known to the AI.
///
/// Populated during AI initialization from every building sector that owns an
/// AI-house door. A house carries its exact interior arena slot, its building
/// identity, and its door indices so pursuers / investigators can pick the
/// right gate to enter / exit through.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct House {
    /// Arena slot (into `FastFindGrid::sectors`) of the building's interior
    /// motion area.
    pub sector_index: crate::fast_find_grid::SectorIndex,
    /// Building index (into canonical `BuildingState`) if this sector is
    /// linked to one. The same index addresses the tenant list. `None` when the
    /// sector isn't proto-linked to a building (e.g. script-synthesised
    /// portals).
    pub building_index: Option<crate::sector::BuildingIdx>,
    /// Doors that connect this building to the outside.  Indices into
    /// the canonical interactable door table.
    pub door_indices: Vec<u32>,
    /// Whether this building carries an arrow reserve. Populated from
    /// the GUYS/CAVE tenant chunk.
    pub arrow_reserve: bool,
}

/// Global / shared AI state, conceptually module-static.
#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    smart_default::SmartDefault,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub struct AiGlobalState {
    pub green_alert_soldiers: u16,
    pub yellow_alert_soldiers: u16,
    pub red_alert_soldiers: u16,

    /// Valid soldier allegiances sampled during mission AI initialization.
    /// Like Original's camp-presence flags, this is not recomputed after
    /// deaths or camp changes. The set also supports multi-team hostility.
    pub soldier_camps: std::collections::BTreeSet<crate::element_kinds::Camp>,

    pub stupid_soldiers_cheat: bool,
    pub freeze: bool,

    pub overall_alert_status: AlertLevel,
    pub overall_villain_alert_status: AlertLevel,

    /// Ambush points in the current mission.
    pub ambush_points: Vec<AmbushPoint>,
    /// Seek points shared between all NPCs.
    pub seek_points: Vec<SeekPoint>,
    /// Archery sectors in the current mission.
    pub archery_sectors: Vec<SectorArchery>,

    /// Saved random seed value for deterministic replay.
    pub saved_random_seed: i64,

    /// Per-remark forbidden-until-frame table.
    pub remarks_forbidden_till_frame: Vec<u32>,
    /// Active forbidden remarks.
    pub forbidden_remarks: Vec<ForbiddenRemark>,
    /// Screen remarks to display.
    pub screen_remarks: Vec<ScreenRemark>,

    // Debug display toggles. `attribute_display` gates the AI-log overlay and
    // `speech_display` the Babylon console banner: presentation only, so
    // neither enters a save or the state hash (RH-026). Both were serialized
    // before v97; genuine v96 saves carrying them are tolerated at the
    // version-gated save boundary (`decode_payload` in `save_file.rs`),
    // which discards these keys before migration. They must not become
    // deserializable here: a present v96 `true` would otherwise restore
    // into live state, and the engine's own serde restore never runs
    // `clear_runtime_only_state`.
    #[serde(skip)]
    #[state_hash(skip)]
    pub attribute_display: bool,
    /// `BABYLON` console toggle. No engine consumer yet: the speech overlay
    /// it names is not ported (TODO).
    #[serde(skip)]
    #[state_hash(skip)]
    pub speech_display: bool,
    /// `GOLDENEYE` cheat. Gameplay state, not presentation: while set,
    /// `ai_vision::compute_visibility` returns zero for PC targets, so NPC
    /// detection changes. A ranked simulation field set from
    /// `SimConfig::golden_eye` and `SetGoldenEyeMode`, so it stays serialized
    /// and hashed.
    pub golden_eye_mode: bool,
    /// `DIES IRAE` cheat — "thunder of God" toggle. While active the
    /// vengeance path (Ezekiel 25:17 reference) is applied, killing
    /// targets chosen by the selected-view-element overlay. Consumers
    /// that still need porting should read this flag on
    /// `AiGlobalState`.
    pub ezekiel_2517: bool,

    pub current_speech_variant: u16,

    /// Repulsive points: NPCs avoid these areas during pathfinding.
    /// Scripts add/remove them by integer ID.
    pub repulsive_points: Vec<RepulsivePoint>,

    /// Next auto-incrementing ID for repulsive points. IDs start at 1.
    #[default(1)]
    pub next_repulsive_point_id: i32,

    /// Cached door geometry for finding a door an enemy could be behind.
    /// Populated at level load and kept in the save snapshot so any
    /// door-state-dependent authorization cache survives restore.
    pub door_seek_infos: Vec<DoorSeekInfo>,

    /// Reinforcement doors: (inner position, door index, exit point).
    /// Used by forest retreats to find the nearest map exit
    /// and animate the NPC running to the door's exit point.
    /// Populated at level load.
    pub reinforcement_doors: Vec<ReinforcementDoorInfo>,

    /// Non-gate reinforcement points, used when a summon has no door to pass.
    /// Populated at level load.
    ///
    /// Both offmap fields were added after save versions 96 and 97: a v96
    /// or v97 document written before them must decode with no off-map
    /// bookkeeping, defaulting to an empty budget.
    /// `SAVE_FORMAT_VERSION` is not bumped for additive fields.
    #[serde(default)]
    pub offmap_entries: Vec<OffmapEntry>,
    /// Per-mission budget for bodies summoned from outside the map.
    #[serde(default)]
    pub offmap_budget: OffmapReinforcementBudget,

    /// Buildings the AI knows about - populated during AI initialization from
    /// every building-interior sector that owns an AI-house door, with each
    /// house's exact arena slot and doors filled in.
    pub houses: Vec<House>,

    /// Owner-ordered mirror of human primary-target multiplicity.
    /// Original-game AI resets and increments these 16-bit counters directly
    /// on target humans, so later owners in the same actor pass observe the
    /// exact serial mutation history. Original explicitly does not serialize
    /// this scratch field, so a loaded session starts it empty and then
    /// preserves owner-ordered mutations. The serde skip is Original's
    /// persistence behaviour; both fields are hashed
    /// (`#[state_hash(include)]`) because the owner-ordered counters and
    /// their initialization latch bias primary-target selection by later
    /// owners in the same pass.
    #[serde(skip)]
    #[state_hash(include)]
    pub primary_target_multiplicity_scratch: std::collections::BTreeMap<HumanHandle, u32>,
    #[serde(skip)]
    #[state_hash(include)]
    pub primary_target_multiplicity_initialized: bool,
}

impl AiGlobalState {
    pub fn npcs_can_be_enemies(&self, diplomacy: &crate::diplomacy::DiplomacyState) -> bool {
        if !diplomacy.npc_faction_wars() {
            return false;
        }
        self.soldier_camps.iter().enumerate().any(|(index, camp)| {
            self.soldier_camps
                .iter()
                .skip(index + 1)
                .any(|other| diplomacy.is_hostile(*camp, *other))
        })
    }

    pub fn overall_villain_alert(&self) -> AlertLevel {
        if self.red_alert_soldiers > 0 {
            AlertLevel::Red
        } else if self.yellow_alert_soldiers > 0 {
            AlertLevel::Yellow
        } else {
            AlertLevel::Green
        }
    }

    pub fn reset_seek_points(&mut self) {
        self.seek_points.clear();
    }

    pub fn reset_ambush_points(&mut self) {
        self.ambush_points.clear();
    }

    pub fn reset_archery_sectors(&mut self) {
        self.archery_sectors.clear();
    }

    pub fn init_green_yellow_red_alert_soldiers(&mut self) {
        self.green_alert_soldiers = 0;
        self.yellow_alert_soldiers = 0;
        self.red_alert_soldiers = 0;
    }

    /// Count one soldier into the alert population and refresh the derived
    /// overall alert statuses. Publication, garrison summons and native
    /// wake-ups all go through here so the counters describe the soldiers the
    /// tick actually simulates.
    pub fn count_alert_soldier(&mut self, alert: AlertLevel) {
        let count = match alert {
            AlertLevel::Green => &mut self.green_alert_soldiers,
            AlertLevel::Yellow => &mut self.yellow_alert_soldiers,
            AlertLevel::Red => &mut self.red_alert_soldiers,
        };
        *count = count
            .checked_add(1)
            .expect("soldier alert counter overflow at activation");
        let overall = self.overall_villain_alert();
        self.overall_alert_status = overall;
        self.overall_villain_alert_status = overall;
    }

    /// Add a seek-point direction, either merging it into an existing
    /// nearby seek point or creating a new one.
    pub fn add_seek_point_direction(&mut self, dir: &SeekPointDirection) {
        // Check all existing seek points in reverse order
        for sp in self.seek_points.iter_mut().rev() {
            if sp.add_if_near(dir) {
                return;
            }
        }
        // No nearby point found — create a new one
        let mut new_sp = SeekPoint::from_direction(dir);
        new_sp.id = self.seek_points.len() as u16;
        self.seek_points.push(new_sp);
    }

    /// Snap `pos` onto a nearby seek point, chosen at random from those
    /// within the maximum-axis distance from self to `pos`, scaled by
    /// `distance_factor` and increased by `abs_distance`
    /// (with a +100 penalty for level changes). Returns `true` if a
    /// candidate was found and `pos` was overwritten.
    pub fn set_pos_on_near_seek_point(
        &self,
        sim: &crate::sim_rng::SimulationContext,
        me_pos: Position,
        pos: &mut Position,
        distance_factor: f32,
        abs_distance: u16,
    ) -> bool {
        let base_dx = (me_pos.x - pos.x).abs();
        let base_dy = (me_pos.y - pos.y).abs();
        // The original game narrows the computed floating-point limit to 16 bits before it
        // examines candidates. This truncation is observable for ordinary
        // fractional actor positions, not merely at overflow boundaries.
        let distance_limit = (base_dx.max(base_dy) * distance_factor + abs_distance as f32) as u16;

        let mut candidates: Vec<usize> = Vec::new();
        for (idx, sp) in self.seek_points.iter().enumerate() {
            let dx = (sp.position.x - pos.x).abs();
            let dy = (sp.position.y - pos.y).abs();
            let mut distance = dx.max(dy) as u16;
            if sp.position.level != pos.level {
                distance = distance.wrapping_add(100);
            }
            if distance < distance_limit {
                candidates.push(idx);
            }
        }

        if candidates.is_empty() {
            return false;
        }
        let pick = crate::sim_rng::usize(
            sim,
            crate::sim_rng::RngSite::NearSeekPoint,
            0..candidates.len(),
        );
        *pos = self.seek_points[candidates[pick]].position;
        true
    }

    /// Post-process seek points near building doors: teleport them inside.
    pub fn teleport_seek_points_inside_doors(&mut self) {
        for sp in &mut self.seek_points {
            for door_info in &self.door_seek_infos {
                if door_info.door_type == crate::gate::DoorType::Building {
                    let dx = sp.position.x - door_info.point_out.x;
                    let dy = sp.position.y - door_info.point_out.y;
                    let max_norm = dx.abs().max(dy.abs());
                    if max_norm <= 5.0 {
                        sp.position = door_info.position_in;
                        // First matching door wins: the point has moved
                        // inside, so later doors must not re-teleport it.
                        break;
                    }
                }
            }
        }
    }

    /// Upgrade `House::sector_index` values written before it became an exact
    /// arena slot.
    ///
    /// Old saves stored the script-facing public sector number there. Per
    /// house, in order: the exact interior slot shared by all of its doors,
    /// the unique sector carrying its building index, or the unique
    /// motion-area sector carrying its legacy public number. The last rule
    /// first recognises a value this upgrade already wrote, so running it
    /// again on the same save cannot reinterpret an exact slot as a number.
    /// Anything else panics instead of guessing: attaching a house to the wrong
    /// building.
    pub fn exactify_house_sector_indices(
        &mut self,
        level: &crate::fast_find_grid::LevelGrid,
        doors: &[crate::gate::Door],
    ) {
        for (ordinal, house) in self.houses.iter_mut().enumerate() {
            let stored = house.sector_index;

            // Rule 1: every door carries the same exact interior endpoint.
            // A door without one, or doors that disagree, fall through: old
            // saves can hold a single merged house with doors into several
            // buildings, and the building index below is then the best key.
            let mut from_doors = None;
            for &door_index in &house.door_indices {
                let door = doors.get(door_index as usize).unwrap_or_else(|| {
                    panic!("house {ordinal} references missing door {door_index}")
                });
                match (door.sector_in_index, from_doors) {
                    (Some(index), None) => from_doors = Some(index),
                    (Some(index), Some(previous)) if previous == index => {}
                    _ => {
                        from_doors = None;
                        break;
                    }
                }
            }
            if let Some(index) = from_doors {
                level.sectors.get(usize::from(index)).unwrap_or_else(|| {
                    panic!("house {ordinal} door interior sector {index} is absent from the grid")
                });
                house.sector_index = index;
                continue;
            }

            // Rule 2: the unique sector carrying this house's building index.
            if let Some(building_index) = house.building_index {
                let matches = level
                    .sectors
                    .iter()
                    .enumerate()
                    .filter(|(_, sector)| sector.building_index == Some(building_index))
                    .map(|(index, _)| {
                        crate::fast_find_grid::SectorIndex::new(index as u32)
                            .expect("sector index equals the null sentinel")
                    })
                    .collect::<Vec<_>>();
                match matches.as_slice() {
                    [index] => {
                        house.sector_index = *index;
                        continue;
                    }
                    [] => {}
                    _ => panic!(
                        "house {ordinal} building index {building_index:?} names multiple sectors {matches:?}"
                    ),
                }
            }

            // A previous run may already have written an exact arena slot
            // here; such a slot always names a motion-area sector and agrees
            // with the public interior endpoint of every door. Never run the
            // legacy number interpretation on that value.
            let stored_is_exact = level
                .sectors
                .get(usize::from(stored))
                .is_some_and(|sector| {
                    sector.sector_type.is_motion()
                        && sector.sector_type.is_area()
                        && house.door_indices.iter().all(|&door_index| {
                            doors
                                .get(door_index as usize)
                                .is_none_or(|door| door.sector_in == sector.sector_number)
                        })
                });
            if stored_is_exact {
                continue;
            }

            // Rule 3: the stored value is a pre-`SectorIndex` public number.
            // Prefer the doors' common public endpoint: they are canonical,
            // and writing a slot consistent with them keeps this rule
            // idempotent on the next load.
            let mut door_number = None;
            for &door_index in &house.door_indices {
                let door = doors.get(door_index as usize).unwrap_or_else(|| {
                    panic!("house {ordinal} references missing door {door_index}")
                });
                match door_number {
                    None => door_number = Some(door.sector_in),
                    Some(previous) => assert_eq!(
                        previous, door.sector_in,
                        "house {ordinal} doors disagree on their public interior sector"
                    ),
                }
            }
            let number = match door_number {
                Some(number) => number,
                None => {
                    let Ok(public) = u16::try_from(stored.get()) else {
                        panic!(
                            "house {ordinal} stored sector {stored} is not a legacy public number and has no door or building identity"
                        );
                    };
                    crate::sector::SectorNumber::new(public as i16)
                }
            };
            let candidates = level
                .sector_indices_for_number(number)
                .into_iter()
                .filter(|index| {
                    let sector = &level.sectors[usize::from(*index)];
                    sector.sector_type.is_motion() && sector.sector_type.is_area()
                })
                .collect::<Vec<_>>();
            match candidates.as_slice() {
                [index] => house.sector_index = *index,
                _ => panic!(
                    "house {ordinal} with stored sector {stored}, building index {:?} and public number {number} cannot be resolved exactly: {candidates:?}",
                    house.building_index
                ),
            }
        }
    }
}

// ---------------------------------------------------------------------------
