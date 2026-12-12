//! Read-only RPC diagnostic builders. No request queue or transport ownership.
use crate::http_server::ReplayStatus;
use crate::http_server::SessionFacts;
use crate::http_server::types::CampaignFacts;
#[cfg(any(test, feature = "script-rpc", target_arch = "wasm32"))]
use crate::http_server::{Reply, ReplyBody, RpcError};
use robin_engine::engine::{Engine, LevelAssets};
#[cfg(any(feature = "script-rpc", target_arch = "wasm32"))]
use robin_engine::natives as engine_natives;
use robin_engine::{
    coordinates as engine_coordinates, element as engine_element, engine as engine_api,
    position_interface as engine_position_interface, profiles as engine_profiles,
    scb as engine_scb, weapons as engine_weapons,
};
use robin_modding_tools::decompile as assets_decompile;
#[cfg(any(feature = "script-rpc", target_arch = "wasm32"))]
pub(crate) fn info_json() -> serde_json::Value {
    serde_json::json!({
        "name": "robin-hood-script-rpc",
        "endpoints": [
            {"method": "GET",  "path": "/natives",            "desc": "list every NativeFn (index, name, params, return type)"},
            {"method": "GET",  "path": "/engine-dump",        "desc": "full serialized engine for ad-hoc debug"},
            {"method": "GET",  "path": "/level-assets",       "desc": "level-scoped static assets for ad-hoc debug, including static fast-grid sectors plus runtime fast-grid flags"},
            {"method": "GET",  "path": "/host-debug",         "desc": "host/UI state for ad-hoc debug, including trajectory preview and mouse hover fields"},
            {"method": "GET",  "path": "/script",             "desc": "mission-script class & function listing"},
            {"method": "GET",  "path": "/script/decompile",   "desc": "decompile to TypeScript-like pseudocode (?class=Foo)"},
            {"method": "GET",  "path": "/state",              "desc": "last published mission snapshot, terminal block and this run's evidence paths; answered off the mission queue so it survives a deadlocked or finished mission"},
            {"method": "GET",  "path": "/campaign-persistence", "desc": "browser profile/campaign persistence probe: digests, counts and error kinds only; answered off the queue so it works at the main menu"},
            {"method": "GET",  "path": "/events",             "desc": "multiplayer session event ring, oldest first (?since=<seq>&limit=<n>) → {events, next_seq}"},
            {"method": "POST", "path": "/native",             "desc": "invoke one native: {op, args, this?}"},
            {"method": "POST", "path": "/batch",              "desc": "invoke many natives on one tick: {calls: [{op, args, this?}]}"},
            {"method": "POST", "path": "/console",            "desc": "run a debug-console command: {command: '...'}"},
            {"method": "POST", "path": "/command",            "desc": "apply a PlayerCommand (externally-tagged JSON enum)"},
            {"method": "POST", "path": "/mission-result",     "desc": "end the running mission: {result: 'won' | 'lost' | 'aborted'}; the tick returns the matching GameCode and the terminal debriefing, leaderboard and campaign handoff run as they do for a script-driven end"},
            {"method": "GET",  "path": "/screenshot",         "desc": "PNG at the requested frame. Query: frame (absolute sim frame), full_map, w, h (aspect-preserving max bounds), hide_ui, view_cones, pc_sight, motion_graph, all_obstacles, elevation, noise, sound_source, actor_info, script_zones, door, projection_areas, railroad, probability, company_number, combat_energy, light_zones, animation_lines, seek_points, fps, sprite_masks, entity_ids (bool flags)"},
            {"method": "POST", "path": "/step-forward",       "desc": "Run N engine ticks with --start-paused. Body {n: N, auto_dismiss: bool, dismissals: [{kind, result}], synchronized_multiplayer: bool}; live multiplayer requires explicit synchronized_multiplayer=true on the host and reconnects peers from the result."},
            {"method": "POST", "path": "/step-back",          "desc": "Rewind N frames via the rewind buffer. Body {n: N, auto_dismiss, dismissals}; the modal policy matches step-forward. Fails if target frame is older than the oldest retained snapshot."},
            {"method": "POST", "path": "/go-to-frame",        "desc": "Seek to an absolute simulation frame in live play or recording ordinal in replay. Body {frame: N, auto_dismiss, dismissals}; replay ordinals include all saves and reloads."},
        ],
    })
}

#[cfg(any(feature = "script-rpc", target_arch = "wasm32"))]
pub(crate) fn list_natives_json() -> serde_json::Value {
    let mut entries = Vec::new();
    for i in 0u32..512 {
        if let Ok(n) = engine_natives::NativeFn::try_from(i) {
            let name: &'static str = n.into();
            let sig = engine_natives::native_signature_by_name(name);
            entries.push(serde_json::json!({
                "index": i,
                "name": name,
                "return_type": sig.map(|s| s.return_type),
                "params": sig.map(|s| {
                    s.params.iter().map(|p| serde_json::json!({"type": p.ty, "name": p.name})).collect::<Vec<_>>()
                }),
            }));
        }
    }
    serde_json::json!({"natives": entries})
}

/// `/state` answered from this process's own surface.
///
/// One builder for every transport: the native listener maps its error to a
/// status, the browser bridge to a rejected promise. Neither goes near the
/// mission queue, which is exactly what stops answering when the game thread
/// deadlocks or the mission ends.
#[cfg(any(test, feature = "script-rpc", target_arch = "wasm32"))]
pub(crate) fn state_reply() -> Reply {
    // No mission has reached an RPC boundary yet; there is no last-known state
    // to report, and inventing one would be a lie with a timestamp.
    crate::observability::state_document()
        .map(ReplyBody::Json)
        .ok_or_else(|| RpcError::unavailable_capability("engine not ready — no mission state yet"))
}

/// One `/events` page from the process ring, for every transport.
///
/// `limit` defaults to [`crate::observability::DEFAULT_PAGE`] and is capped by
/// the ring; `since` is the previous page's `next_seq`.
#[cfg(any(test, feature = "script-rpc", target_arch = "wasm32"))]
pub(crate) fn events_document(
    since: Option<u64>,
    limit: Option<usize>,
) -> Result<serde_json::Value, RpcError> {
    let limit = limit.unwrap_or(crate::observability::DEFAULT_PAGE);
    if limit == 0 {
        return Err(RpcError::invalid_request("limit must be > 0"));
    }
    let page = crate::observability::events_page(since, limit);
    serde_json::to_value(page).map_err(|error| RpcError::internal(format!("event page: {error}")))
}

/// The transport-neutral body of a browser `rh_rpc` call for a method that
/// never queues.
///
/// `params` is the already-decoded JS parameter object: `null`/absent for
/// `/state`, `{since, limit}` for `/events`. The native listener builds the same
/// two answers from [`state_reply`] and [`events_document`]; only the browser
/// needs the method dispatch.
#[cfg(target_arch = "wasm32")]
pub(crate) fn observability_reply(method: &str, params: serde_json::Value) -> Reply {
    match method {
        "state" => state_reply(),
        "events" => {
            let params: Option<EventsParams> = serde_json::from_value(params)
                .map_err(|error| RpcError::invalid_request(format!("events params: {error}")))?;
            let EventsParams { since, limit } = params.unwrap_or_default();
            events_document(since, limit).map(ReplyBody::Json)
        }
        _ => panic!("{method} is not an observability method"),
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct EventsParams {
    since: Option<u64>,
    limit: Option<usize>,
}

/// Build the stable public state response without acquiring request authority.
///
/// `transport` is the mission's transport when one is admitted; its absence is
/// what makes `multiplayer` `null`, exactly as a single-player mission reports.
pub(crate) fn snapshot_state(
    engine: &Engine,
    assets: &LevelAssets,
    replay: Option<ReplayStatus>,
    transport: Option<&crate::host::HostTransport>,
    session: Option<SessionFacts>,
) -> serde_json::Value {
    let replay = replay.map(|s| {
        serde_json::json!({
            "frame": s.frame,
            "total": s.total,
            "paused": s.paused,
            "checkpoint_seek": true,
        })
    });
    let multiplayer = transport.and_then(|transport| {
        transport.net().map(|net| {
            let session = session.expect("an admitted transport reports its session facts");
            multiplayer_state(transport, net, session)
        })
    });
    serde_json::json!({
        "frame": engine.frame_counter(),
        "map": engine.mission_map_name(),
        "replay": replay,
        "multiplayer": multiplayer,
        "campaign": campaign_state(engine, assets, transport),
    })
}

/// Project the host's authoritative campaign onto the `/state` wire shape.
///
/// A peer is a deterministic follower: it has no campaign of its own to
/// publish, and two competing sources would make the proof walk untrustworthy,
/// so only the host (or a lone process with no transport) answers. Nothing here
/// reads log text or `/engine-dump`; every value comes from the engine's own
/// `Campaign` and the harness profile catalogue. `sherwood_mission_idx` is the
/// game's own HQ index so the proof driver never hardcodes one.
fn campaign_state(
    engine: &Engine,
    assets: &LevelAssets,
    transport: Option<&crate::host::HostTransport>,
) -> Option<serde_json::Value> {
    if transport.is_some_and(|transport| {
        transport.local_seat() != robin_engine::player_command::PlayerId::HOST
    }) {
        return None;
    }
    let campaign = engine.campaign();
    let suggested_choice = campaign.suggested_next_mission(&assets.profile_manager);
    let complete = campaign.is_complete(&assets.profile_manager);
    // The map is waiting for a choice when the game is sitting on the HQ with
    // no committed next mission and either a real field mission to launch or
    // the current Pseudo blazon candidate to resolve.
    let awaiting_choice = !complete
        && campaign.current_mission_idx == Some(campaign.get_sherwood_mission_idx())
        && campaign.next_mission_idx.is_none()
        && suggested_choice.is_some();
    let facts = CampaignFacts {
        current_mission: campaign.current_mission_idx,
        sherwood_mission_idx: campaign.get_sherwood_mission_idx(),
        accessible_mission_indices: campaign.accessible_mission_indices.clone(),
        next_mission_idx: campaign.next_mission_idx,
        suggested_choice,
        complete,
        mission_count: campaign.missions.len(),
        // H12 ends the campaign before the whole catalogue (optional and
        // mutually exclusive missions are never entered), so the proof is
        // checked against what the game actually completed, not catalogue size.
        completed_mission_count: campaign
            .missions
            .iter()
            .filter(|mission| mission.status == robin_engine::mission::MissionStatus::Won)
            .count(),
        awaiting_choice,
    };
    Some(serde_json::to_value(facts).expect("campaign facts serialize"))
}

/// The HQ deployment facts a driver needs to compose a mission team.
///
/// The Sherwood script admits an arriving PC into `mission_team_indices` while
/// the team is below the committed mission's beam-me quota, and the HUD offers
/// `StartMission` only once that team meets the mission's required characters
/// and actions. A driver that selects the men the mission needs is doing what
/// the player does with the icons above the portrait bar; it needs those same
/// facts published instead of re-deriving the profile rules or guessing.
///
/// `None` unless the campaign is sitting at the HQ with a mission it can name.
///
/// A Pseudo mission is also named here when one is committed or is the
/// current blazon candidate: it is a blazon campaign event with a zero
/// beam-me quota, resolved through the HUD's men-to-blazon conversion
/// rather than a launch. The blazon facts
/// (`blazons_to_win`, `blazons_current`, the three conversion predicates
/// and the convertible-peasant roster) are the same values the HUD
/// evaluates, so a driver composes the conversion honestly instead of
/// chasing beam-me slots that can never fill.
fn sherwood_deployment(
    engine: &Engine,
    assets: &LevelAssets,
    local_seat: robin_engine::player_command::PlayerId,
) -> Option<serde_json::Value> {
    let campaign = engine.campaign();
    let sherwood_idx = campaign.get_sherwood_mission_idx();
    if campaign.current_mission_idx != Some(sherwood_idx) {
        return None;
    }
    let mission_idx = campaign
        .next_mission_idx
        .or_else(|| campaign.suggested_next_mission(&assets.profile_manager))?;
    let profile = campaign
        .missions
        .get(mission_idx)?
        .profile(&assets.profile_manager);
    let selected = engine.hero_selection(local_seat);
    // The seat whose coop assignment owns each PC — the same attribution
    // `initialize_coop_party` stamps into `SeatState::assigned_character`
    // and `coop_can_select` enforces. `None` for a PC no seat owns; a
    // driver must never guess a seat from a pc_id range.
    let owning_seat = |id: robin_engine::element::EntityId| {
        engine
            .seats()
            .iter()
            .position(|seat| seat.assigned_character == Some(id))
    };

    let candidates: Vec<serde_json::Value> = engine
        .pc_ids()
        .iter()
        .filter_map(|&id| {
            let pc = engine.get_entity(id)?.pc_data()?;
            let campaign_character = pc.campaign_description_index;
            let profile_idx = campaign_character
                .and_then(|idx| campaign.characters.get(idx as usize))
                .and_then(|description| description.character_profile_idx);
            let satisfies = profile_idx.map_or_else(Vec::new, |profile_idx| {
                let Some(character) = assets.profile_manager.get_character(profile_idx) else {
                    return Vec::new();
                };
                requirement_satisfactions(
                    &profile.required_character_indices,
                    &profile.required_actions,
                    profile_idx,
                    character,
                )
            });
            Some(serde_json::json!({
                // The entity-table index as a bare number, not the `EntityId`
                // enum: `{"SelectPc": {"pc_id": {"Pc": N}}}` is the command
                // wire shape, and the index is what the driver echoes back in
                // it. Publishing the enum here would make every candidate
                // fail a numeric check downstream (gate6 H39/H40: every HQ
                // requirement reported unavailable, zero selects posted).
                "pc_id": id.index(),
                "campaign_character": campaign_character,
                "profile_index": profile_idx.map(|idx| idx.0),
                "selected": selected.contains(&id),
                "owning_seat": owning_seat(id),
                "satisfies": satisfies,
            }))
        })
        .collect();

    // Non-VIP gang members in roster order, mapped to their PC ids: the
    // men a player would send to the blazon altar for a Pseudo event.
    let convertible_pc_ids: Vec<usize> = campaign
        .gang_indices
        .iter()
        .filter(|&&gi| {
            campaign
                .characters
                .get(gi)
                .and_then(|desc| desc.character_profile_idx)
                .and_then(|cpi| assets.profile_manager.get_character(cpi))
                .is_some_and(|character| !character.vip)
        })
        .filter_map(|&gi| {
            candidates.iter().find_map(|candidate| {
                if candidate.get("campaign_character").and_then(|v| v.as_u64()) != Some(gi as u64) {
                    return None;
                }
                candidate
                    .get("pc_id")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
            })
        })
        .collect();

    Some(serde_json::json!({
        "mission_idx": mission_idx,
        "committed": campaign.next_mission_idx.is_some(),
        "control": format!("{:?}", engine.sim_config().coop.control),
        "mission_team_indices": campaign.mission_team_indices,
        "mission_type": format!("{:?}", profile.mission_type),
        "is_pseudo": campaign.mission_is_pseudo(mission_idx, &assets.profile_manager),
        "beam_mes": profile.number_of_beam_mes,
        "blazons_to_win": profile.number_of_blazons_to_win,
        "blazons_current": campaign.get_value(robin_engine::campaign::CampaignValue::Blazon),
        "can_convert_merry_men": campaign.can_convert_merry_men_to_blazons(
            mission_idx,
            &assets.profile_manager
        ),
        "can_convert_money": campaign.can_convert_money_to_blazons(
            mission_idx,
            &assets.profile_manager
        ),
        "can_convert_mission": campaign.can_convert_mission_to_blazons(
            mission_idx,
            &assets.profile_manager
        ),
        "convertible_pc_ids": convertible_pc_ids,
        "required_characters": profile.required_character_indices,
        "required_actions": profile
            .required_actions
            .iter()
            .map(|action| format!("{action:?}"))
            .collect::<Vec<_>>(),
        "team_requirements_met": campaign.mission_requirements_met(&assets.profile_manager),
        "candidates": candidates,
    }))
}

/// Which of a mission's team requirements one candidate PC covers.
///
/// The HUD gate and the Sherwood script both evaluate
/// [`robin_engine::campaign::character_satisfies_mission_action`] against the
/// mission team; publishing that same answer per PC keeps a driver from
/// re-deriving the profile rules (or guessing at them).
pub(crate) fn requirement_satisfactions(
    required_characters: &[u32],
    required_actions: &[engine_profiles::Action],
    profile_idx: engine_profiles::CharacterProfileIdx,
    character: &engine_profiles::CharacterProfile,
) -> Vec<String> {
    let mut satisfies = Vec::new();
    if required_characters.contains(&profile_idx.0) {
        satisfies.push(format!("character:{}", profile_idx.0));
    }
    for &action in required_actions {
        if robin_engine::campaign::character_satisfies_mission_action(character, action) {
            satisfies.push(format!("action:{action:?}"));
        }
    }
    satisfies
}

/// Project one admitted session onto the `/state` wire shape. Every value is
/// read from the live transport, timeline or game operation; nothing here is
/// derived from log text.
///
/// `None` until the host's Welcome has been adopted: channels exist from the
/// moment a session is admitted, but the roster and the simulation config arrive
/// with that Welcome. Reporting the block without them — or with a guessed
/// player count — would describe a session that does not exist yet.
fn multiplayer_state(
    transport: &crate::host::HostTransport,
    net: &crate::multiplayer::NetChannels,
    session: SessionFacts,
) -> Option<serde_json::Value> {
    // Channels exist from the moment a session is admitted, but the roster
    // arrives with the host's Welcome; before it there is no session shape to
    // report and no player count to guess.
    let config = transport.mission_sim_config()?;
    let pending_transition = transport.pending_snapshot_transition().map(|(id, kind)| {
        let payload = match kind {
            crate::host::PendingSnapshotTransitionKind::Save => {
                serde_json::json!("Save")
            }
            crate::host::PendingSnapshotTransitionKind::CampaignExit(exit_code) => {
                serde_json::json!({"CampaignExit": exit_code.wire_name()})
            }
        };
        serde_json::json!({
            "id": serde_json::to_value(id).expect("snapshot transition id serializes"),
            "payload": payload,
            "awaiting": net.transition_awaiting_seats(),
        })
    });
    Some(serde_json::json!({
        "local_seat": transport.local_seat().0,
        "expected_players": config.coop.players,
        "admission": session.admission.wire_name(),
        "begin_sim_frame": session.begin_sim_frame,
        "pending_transition": pending_transition,
        "last_compared_hash_frame": session.last_compared_hash_frame,
        "desync_count": session.desync_count,
        "final_operation": session.final_operation.wire_name(),
        "connect_string": net.connect_string(),
    }))
}

pub(crate) fn snapshot_host_debug(
    engine: &Engine,
    frontend: &crate::host::HostFrontend,
    local_seat: robin_engine::player_command::PlayerId,
    assets: &LevelAssets,
    sherwood: Option<crate::sherwood_hud::SherwoodHudDebug>,
) -> serde_json::Value {
    let selected_action = engine.selected_action_for_seat(local_seat);
    let selected_pc = engine.hero_selection(local_seat).first().copied();
    let selected_pc_state = selected_pc.and_then(|id| {
        engine.get_entity(id).map(|entity| {
            serde_json::json!({
                "id": id,
                "kind": entity.kind(),
                "pc_current_action": entity.pc_data().map(|pc| pc.current_action),
                "actor_action_state": entity.actor_data().map(|actor| actor.action_state),
                "position_map": entity.element_data().position_map(),
                "position_3d": entity.element_data().position(),
                "layer": entity.element_data().layer(),
                "direction": entity.element_data().direction(),
            })
        })
    });
    let preview = frontend.trajectory_preview();
    let last_preview_point = preview.points().last().map(|point| {
        serde_json::json!({
            "position": point.position,
            "time": point.time,
        })
    });
    let bow_hover = match (
        selected_action,
        selected_pc,
        frontend.input.feedback.focused_entity_id,
    ) {
        (engine_profiles::Action::Bow, Some(pc_id), Some(target_id)) => {
            let (target_status, shoot_mode) =
                engine.can_shoot_with_bow_at(assets, pc_id, target_id);
            Some(serde_json::json!({
                "target_id": target_id,
                "target_status": format!("{target_status:?}"),
                "shoot_mode": format!("{shoot_mode:?}"),
                "range_debug": bow_range_debug(engine, assets, pc_id, target_id),
            }))
        }
        _ => None,
    };

    // The Sherwood HUD surface a driver may act on: the same layout the game
    // hit-tests, plus the confirmation that currently owns input. `null` when
    // the caller has no interactive Sherwood frontend to report.
    let sherwood = sherwood.map(|debug| {
        let rect = debug.layout.start_mission;
        serde_json::json!({
            "start_mission": { "x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h },
            "start_mission_offered": debug.start_mission_offered,
            "start_mission_enabled": debug.start_mission_enabled,
            "confirmation": debug.confirmation.map(|kind| kind.as_str()),
            "input_blocker": debug.input_blocker,
            "deployment": sherwood_deployment(engine, assets, local_seat),
        })
    });

    serde_json::json!({
        "frame": engine.frame_counter(),
        "selected_action": selected_action,
        "sherwood_hud": sherwood,
        "background_decals": frontend.resources.background_decals,
        "background_patch_blits": engine.background_patch_blits(assets),
        "selection": engine.hero_selection(local_seat),
        "selected_pc": selected_pc_state,
        "valid_trajectory": preview.is_valid(),
        "trajectory_preview_points_len": preview.points().len(),
        "trajectory_preview_start": preview.start(),
        "trajectory_preview_last": last_preview_point,
        "trajectory_preview_layer": preview.layer(),
        "net_crumpled": preview.crumpled(),
        "time_no_mouse_move": preview.hover_ticks(),
        "mouse_map_prev": preview.previous_mouse(),
        "trajectory_mark_count": preview.mark_count(),
        "bow_hover": bow_hover,
        "input": {
            "focused_entity_id": frontend.input.feedback.focused_entity_id,
            "target_drag": frontend.input.gestures.target_drag,
            "double_status_bar_entity_id": frontend.input.feedback.double_status_bar_entity_id,
            "selected_layer": frontend.input.spatial_hit().selected_layer,
            "selected_sector_idx": frontend.input.spatial_hit().selected_sector_idx,
            "selected_patch_idx": frontend.input.spatial_hit().selected_patch_idx,
            "hovered_door_idx": frontend.input.spatial_hit().hovered_door_idx,
            "valid_position_for_move": frontend.input.spatial_hit().valid_position_for_move,
            "mouse_opacity": frontend.input.feedback.mouse_opacity,
            "mouse_shadow_color": frontend.input.feedback.mouse_shadow_color,
            "left_mouse_down": frontend.input.left_mouse_down(),
            "right_mouse_down": frontend.input.controls.right_mouse_down,
            "is_dragging": frontend.input.is_dragging(),
            "is_alt": frontend.input.controls.is_alt,
        },
    })
}

fn bow_debug_ground_y_raw(point: engine_coordinates::WorldPoint3D) -> f32 {
    point.y
}

fn bow_debug_ground_y_projected(point: engine_coordinates::WorldPoint3D) -> f32 {
    point.to_map().y
}

fn game_sector_0_to_15_with_aspect(x: f32, y: f32, aspect_ratio: f32) -> u8 {
    const COS_PI_SIXTEENTH: f32 = 0.980_785_25;
    const SIN_PI_SIXTEENTH: f32 = 0.195_090_32;
    const TAN_PI_EIGHTH: f32 = 0.414_213_57;

    let mut rotated_x = x * COS_PI_SIXTEENTH * aspect_ratio - y * SIN_PI_SIXTEENTH;
    let mut rotated_y = x * SIN_PI_SIXTEENTH * aspect_ratio + y * COS_PI_SIXTEENTH;

    let west = rotated_x < 0.0;
    if west {
        rotated_x = -rotated_x;
    }

    let south = rotated_y > 0.0;
    if !south {
        rotated_y = -rotated_y;
    }

    let east_west = rotated_y < rotated_x;
    let skew = if east_west {
        rotated_y > rotated_x * TAN_PI_EIGHTH
    } else {
        rotated_x > rotated_y * TAN_PI_EIGHTH
    };

    let mut sector = 0u8;
    if west {
        sector |= 8;
    }
    if west ^ south {
        sector |= 4;
    }
    if west ^ south ^ east_west {
        sector |= 2;
    }
    if west ^ south ^ east_west ^ skew {
        sector |= 1;
    }
    sector
}

fn bow_profile_debug(
    engine: &Engine,
    assets: &LevelAssets,
    entity_id: engine_element::EntityId,
) -> Option<serde_json::Value> {
    let entity = engine.get_entity(entity_id)?;
    let (bow_profile_idx, shooting_ability) = match entity {
        engine_element::Entity::Pc(pc) => {
            let idx = usize::from(pc.pc.profile_index);
            let profile = assets.profile_manager.characters.get(idx)?;
            if profile.shooting_weapon_id == 0 {
                return None;
            }
            (profile.shooting_weapon_id, profile.shooting as u32)
        }
        engine_element::Entity::Soldier(soldier) => {
            let idx = usize::from(soldier.soldier.soldier_profile_index);
            let profile = assets.profile_manager.soldiers.get(idx)?;
            if profile.shooting_weapon_id == 0 {
                return None;
            }
            (profile.shooting_weapon_id, profile.shooting as u32)
        }
        _ => return None,
    };

    let bow_profile = assets.profile_manager.get_bow(bow_profile_idx)?;
    let bow_state = engine_weapons::BowState::new(bow_profile_idx, bow_profile, 1);
    Some(serde_json::json!({
        "bow_profile_idx": bow_profile_idx,
        "shooting_ability": shooting_ability,
        "normal_range": bow_profile.normal_shoot.range,
        "long_range": bow_profile.long_shoot.range,
        "has_long_shoot": bow_profile.has_long_shoot,
        "max_range": bow_state.get_max_range(bow_profile),
    }))
}

fn bow_target_points_debug(
    engine: &Engine,
    target_id: engine_element::EntityId,
) -> Option<serde_json::Value> {
    let target = engine.get_entity(target_id)?;
    let range_target = if target.is_human() {
        target.compute_belt_point()
    } else {
        Some(target.element_data().position())
    };
    let preview_target = if target.is_human() {
        target.compute_belt_point()
    } else if target.is_fx_target() {
        target.compute_target_center()
    } else {
        Some(target.element_data().position())
    };

    Some(serde_json::json!({
        "id": target_id,
        "kind": target.kind(),
        "is_human": target.is_human(),
        "is_fx_target": target.is_fx_target(),
        "position_3d": target.element_data().position(),
        "position_map": target.element_data().position_map(),
        "belt_point": target.compute_belt_point(),
        "eyes_point": target.compute_eyes_point(None),
        "fx_center": target.compute_target_center(),
        "range_target_point": range_target,
        "preview_target_point": preview_target,
    }))
}

fn bow_range_math_debug(
    hand_point: engine_coordinates::WorldPoint3D,
    target_point: engine_coordinates::WorldPoint3D,
    max_range: f32,
    forest_target: bool,
) -> serde_json::Value {
    const THROW_ANGLE_BOW: f32 = 0.3;
    let rel_height = hand_point.z - target_point.z;
    let base_radius = if rel_height > 0.0 {
        max_range + rel_height * THROW_ANGLE_BOW.tan()
    } else {
        max_range
    };
    let radius = if forest_target {
        base_radius * 2.0
    } else {
        base_radius
    };

    let dx = target_point.x - hand_point.x;
    let dy_raw = bow_debug_ground_y_raw(target_point) - bow_debug_ground_y_raw(hand_point);
    let dy_projected =
        bow_debug_ground_y_projected(target_point) - bow_debug_ground_y_projected(hand_point);
    let dz = target_point.z - hand_point.z;
    let dy_range_raw = dy_raw * engine_position_interface::INVERSE_ASPECT_RATIO_PROJECTILES;
    let dy_range_projected =
        dy_projected * engine_position_interface::INVERSE_ASPECT_RATIO_PROJECTILES;
    let square_distance_raw = dx * dx + dy_range_raw * dy_range_raw;
    let square_distance_projected = dx * dx + dy_range_projected * dy_range_projected;
    let radius_square = radius * radius;
    let dist_3d_raw = (dx * dx + dy_raw * dy_raw + dz * dz).sqrt();
    let dist_3d_projected = (dx * dx + dy_projected * dy_projected + dz * dz).sqrt();

    serde_json::json!({
        "hand_point": hand_point,
        "target_point": target_point,
        "target_delta": {
            "dx": dx,
            "dy_raw_game": dy_raw,
            "dy_projected_y_minus_z": dy_projected,
            "dz": dz,
        },
        "range": {
            "max_range": max_range,
            "rel_height": rel_height,
            "throw_angle_bow": THROW_ANGLE_BOW,
            "base_radius": base_radius,
            "forest_target": forest_target,
            "radius": radius,
            "radius_square": radius_square,
            "dy_raw_times_projectile_aspect": dy_range_raw,
            "dy_projected_times_projectile_aspect": dy_range_projected,
            "square_distance_raw_game_y": square_distance_raw,
            "square_distance_projected_y_minus_z": square_distance_projected,
            "in_range_raw_game_y": square_distance_raw < radius_square,
            "in_range_projected_y_minus_z": square_distance_projected < radius_square,
            "dist_3d_raw_game_y": dist_3d_raw,
            "dist_3d_projected_y_minus_z": dist_3d_projected,
        },
        "direction": {
            "iso_sector_raw_game_y": engine_position_interface::vector_to_sector_0_to_15_iso(dx, dy_raw),
            "rust_iso_sector_projected_y_minus_z": engine_position_interface::vector_to_sector_0_to_15_iso(dx, dy_projected),
            "game_sector_aspect_raw_game_y": game_sector_0_to_15_with_aspect(
                dx,
                dy_raw,
                engine_position_interface::ASPECT_RATIO,
            ),
            "game_sector_aspect_projected_y_minus_z": game_sector_0_to_15_with_aspect(
                dx,
                dy_projected,
                engine_position_interface::ASPECT_RATIO,
            ),
        },
    })
}

fn bow_range_debug(
    engine: &Engine,
    assets: &LevelAssets,
    pc_id: engine_element::EntityId,
    target_id: engine_element::EntityId,
) -> serde_json::Value {
    let Some(shooter) = engine.get_entity(pc_id) else {
        return serde_json::json!({"error": "missing_shooter", "pc_id": pc_id});
    };
    let Some(target) = engine.get_entity(target_id) else {
        return serde_json::json!({"error": "missing_target", "target_id": target_id});
    };
    let Some(hand_point) = shooter.compute_hand_point(None) else {
        return serde_json::json!({"error": "missing_shooter_hand_point", "pc_id": pc_id});
    };

    let bow_profile = bow_profile_debug(engine, assets, pc_id);
    let max_range = bow_profile
        .as_ref()
        .and_then(|profile| profile.get("max_range"))
        .and_then(serde_json::Value::as_u64)
        .map(|v| v as f32);
    let range_target_point = if target.is_human() {
        target.compute_belt_point()
    } else {
        Some(target.element_data().position())
    };
    let preview_target_point = if target.is_human() {
        target.compute_belt_point()
    } else if target.is_fx_target() {
        target.compute_target_center()
    } else {
        Some(target.element_data().position())
    };
    let forest_target = !target.is_human() && engine.weather().is_forest_level;
    let range_math = match (range_target_point, max_range) {
        (Some(point), Some(max_range)) => Some(bow_range_math_debug(
            hand_point,
            point,
            max_range,
            forest_target,
        )),
        _ => None,
    };
    let preview_direction = preview_target_point.map(|point| {
        let dx = point.x - shooter.element_data().position().x;
        let dy_raw = point.y - shooter.element_data().position().y;
        let dy_projected =
            bow_debug_ground_y_projected(point) - bow_debug_ground_y_projected(shooter.element_data().position());
        serde_json::json!({
            "source_position_3d": shooter.element_data().position(),
            "preview_target_point": point,
            "dx": dx,
            "dy_raw_game": dy_raw,
            "dy_projected_y_minus_z": dy_projected,
            "iso_sector_raw_game_y": engine_position_interface::vector_to_sector_0_to_15_iso(dx, dy_raw),
            "rust_iso_sector_projected_y_minus_z": engine_position_interface::vector_to_sector_0_to_15_iso(dx, dy_projected),
            "game_sector_aspect_raw_game_y": game_sector_0_to_15_with_aspect(
                dx,
                dy_raw,
                engine_position_interface::ASPECT_RATIO,
            ),
            "game_sector_aspect_projected_y_minus_z": game_sector_0_to_15_with_aspect(
                dx,
                dy_projected,
                engine_position_interface::ASPECT_RATIO,
            ),
        })
    });

    serde_json::json!({
        "shooter": {
            "id": pc_id,
            "kind": shooter.kind(),
            "position_3d": shooter.element_data().position(),
            "position_map": shooter.element_data().position_map(),
            "hand_point": hand_point,
            "direction": shooter.element_data().direction(),
            "posture": shooter.element_data().posture(),
            "pc_current_action": shooter.pc_data().map(|pc| pc.current_action),
            "actor_action_state": shooter.actor_data().map(|actor| actor.action_state),
        },
        "target": bow_target_points_debug(engine, target_id),
        "bow_profile": bow_profile,
        "forest_target": forest_target,
        "range_math": range_math,
        "preview_direction": preview_direction,
    })
}

pub(crate) fn engine_dump_json(engine: &Engine) -> Result<serde_json::Value, String> {
    robin_engine::json_value::to_json_value(engine).map_err(|e| e.to_string())
}

pub(crate) fn level_assets_json(
    engine: &Engine,
    assets: &LevelAssets,
) -> Result<serde_json::Value, String> {
    let mut root = serde_json::Map::new();
    root.insert("schema".into(), serde_json::json!("level-assets.v1"));
    root.insert(
        "counts".into(),
        serde_json::json!({
            "level_grid": {
                "lines": assets.navigation.level_grid.lines.len(),
                "sectors": assets.navigation.level_grid.sectors.len(),
                "masks": assets.navigation.level_grid.masks.len(),
                "jump_lines": assets.navigation.level_grid.jump_lines.len(),
                "blocks": assets.navigation.level_grid.blocks.len(),
                "layers": assets.navigation.level_grid.layers.len(),
                "level_repulsive_points": assets.navigation.level_grid.level_repulsive_points.len(),
                "shadow_data": assets.navigation.level_grid.shadow_data.len(),
            },
            "pathfinder_graph": {
                "nodes": assets.navigation.pathfinder_graph.nodes.len(),
                "layers": assets.navigation.pathfinder_graph.layers.len(),
                "links": assets.navigation.pathfinder_graph.static_data.links.len(),
                "link_configs": assets.navigation.pathfinder_graph.static_data.link_configs.len(),
                "move_layers": assets.navigation.pathfinder_graph.static_data.move_layers.len(),
            },
            "profiles": {
                "characters": assets.profile_manager.characters.len(),
                "soldiers": assets.profile_manager.soldiers.len(),
                "civilians": assets.profile_manager.civilians.len(),
                "hth_weapons": assets.profile_manager.hth_weapons.len(),
                "bows": assets.profile_manager.bows.len(),
                "missions": assets.profile_manager.missions.len(),
            },
            "mission_script_programs": assets.scripts.mission_programs.len(),
            "hiking_paths": assets.navigation.hiking_paths.len(),
            "static_sight_obstacles": assets.environment.static_sight_obstacles.len(),
            "accessory_sprite_prototypes": assets.accessory_sprite_prototypes.len(),
            "water_zones": assets.environment.water_zones.zones.len(),
            "material_sectors": assets.environment.material_sectors.sectors.len(),
            "script_locations": assets.scripts.location_count,
            "script_points": assets.scripts.point_count,
            "script_buildings": assets.scripts.building_count,
            "script_hiking_paths": assets.scripts.hiking_path_count,
        }),
    );
    root.insert(
        "pixel_opacity_attached".into(),
        serde_json::json!(assets.attachments.pixel_opacity.is_some()),
    );
    insert_json(&mut root, "fast_grid_runtime", engine.fast_grid())?;

    let mut asset = serde_json::Map::new();
    insert_json(&mut asset, "sprite_scriptor", &*assets.sprite_scriptor)?;
    insert_json(&mut asset, "level_grid", &*assets.navigation.level_grid)?;
    insert_json(
        &mut asset,
        "pathfinder_graph",
        &*assets.navigation.pathfinder_graph,
    )?;
    insert_json(&mut asset, "hiking_paths", &*assets.navigation.hiking_paths)?;
    insert_json(&mut asset, "profile_manager", &*assets.profile_manager)?;
    insert_json(&mut asset, "bank_signature", &assets.bank_signature)?;
    insert_json(
        &mut asset,
        "mission_script_programs",
        &*assets.scripts.mission_programs,
    )?;
    insert_json(&mut asset, "peasant_firstnames", &assets.peasant_firstnames)?;
    insert_json(&mut asset, "peasant_surnames", &assets.peasant_surnames)?;
    insert_json(
        &mut asset,
        "accessory_sprite_prototypes",
        &assets.accessory_sprite_prototypes,
    )?;
    insert_json(
        &mut asset,
        "exclamation_durations",
        &assets.audio.exclamation_durations(),
    )?;
    insert_json(
        &mut asset,
        "source_durations",
        &assets.audio.source_durations(),
    )?;
    insert_json(
        &mut asset,
        "sound_source_required_ids",
        &assets.audio.sound_source_required_ids,
    )?;
    insert_json(
        &mut asset,
        "patch_entity_handles",
        &assets.entities.patch_animation_entities,
    )?;
    insert_json(
        &mut asset,
        "scroll_entity_ids",
        &assets.entities.scroll_entity_ids,
    )?;
    insert_json(
        &mut asset,
        "all_soldier_entity_ids",
        &assets.entities.soldier_entity_ids,
    )?;
    insert_json(
        &mut asset,
        "soldier_subordinate_ids",
        &assets.entities.soldier_subordinate_ids,
    )?;
    insert_json(&mut asset, "water_zones", &assets.environment.water_zones)?;
    insert_json(
        &mut asset,
        "material_sectors",
        &assets.environment.material_sectors,
    )?;
    insert_json(
        &mut asset,
        "static_sight_obstacles",
        &*assets.environment.static_sight_obstacles,
    )?;
    insert_json(
        &mut asset,
        "script_location_count",
        &assets.scripts.location_count,
    )?;
    insert_json(
        &mut asset,
        "script_point_count",
        &assets.scripts.point_count,
    )?;
    insert_json(
        &mut asset,
        "script_location_positions",
        &assets.scripts.location_positions,
    )?;
    insert_json(
        &mut asset,
        "script_location_layers",
        &assets.scripts.location_layers,
    )?;
    insert_json(
        &mut asset,
        "script_location_sectors",
        &assets.scripts.location_sectors,
    )?;
    insert_json(
        &mut asset,
        "script_building_count",
        &assets.scripts.building_count,
    )?;
    insert_json(
        &mut asset,
        "script_hiking_path_count",
        &assets.scripts.hiking_path_count,
    )?;
    insert_json(
        &mut asset,
        "script_zone_grid_indices",
        &assets.scripts.zone_grid_indices,
    )?;
    root.insert("assets".into(), serde_json::Value::Object(asset));

    Ok(serde_json::Value::Object(root))
}

fn insert_json<T>(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &T,
) -> Result<(), String>
where
    T: serde::Serialize + ?Sized,
{
    object.insert(
        key.into(),
        robin_engine::json_value::to_json_value(value).map_err(|e| e.to_string())?,
    );
    Ok(())
}

// ──────────────────────────────────────────────────────────────────
// Replay export transport adapter
// ──────────────────────────────────────────────────────────────────

pub(crate) fn frame_console_response_to_json(
    response: engine_api::FrameConsoleResponse,
) -> serde_json::Value {
    use engine_api::FrameConsoleResponse as R;

    match response {
        R::Ok(message) => serde_json::json!({"kind": "ok", "message": message}),
        R::Unknown => serde_json::json!({"kind": "unknown"}),
        R::NotImplemented(command) => {
            serde_json::json!({"kind": "not_implemented", "command": command})
        }
        R::LoadCampaignRequested(path) => serde_json::json!({
            "kind": "host_followup",
            "variant": "LoadCampaignRequested",
            "path": path,
        }),
        R::DeityInvoked => serde_json::json!({
            "kind": "host_followup",
            "variant": "DeityInvoked",
        }),
    }
}

pub(crate) fn snapshot_script(engine: &Engine) -> serde_json::Value {
    let Some(script) = engine.mission_script() else {
        return serde_json::json!({"loaded": false});
    };
    let scb = script.scb();
    let counts = script.instance_counts();
    let classes: Vec<_> = scb
        .classes
        .iter()
        .map(|c| {
            let funcs: Vec<&str> = c.functions.iter().map(|f| f.name.as_str()).collect();
            let members: Vec<&str> = c.member_variables.iter().map(|m| m.name.as_str()).collect();
            serde_json::json!({
                "name": c.class_name,
                "source_filename": c.source_file,
                "functions": funcs,
                "members": members,
                "quad_count": c.quads.len(),
            })
        })
        .collect();
    serde_json::json!({
        "loaded": true,
        "version": scb.version,
        "class_count": classes.len(),
        "actor_instances": counts.actors,
        "zone_instances": counts.zones,
        "target_instances": counts.targets,
        "scroll_instances": counts.scrolls,
        "waypoint_instances": counts.waypoints,
        "classes": classes,
    })
}

pub(crate) fn decompile_script(engine: &Engine, class: Option<&str>) -> serde_json::Value {
    let Some(script) = engine.mission_script() else {
        return serde_json::json!({"error": "no mission script loaded"});
    };
    let scb = script.scb();
    let source = if let Some(name) = class {
        // Single-class mode: rebuild a minimal ScbFile holding just
        // this class so the existing whole-file decompiler can run on
        // it without us reaching into its private per-class entry
        // points.
        let Some(c) = scb.classes.iter().find(|c| c.class_name == name) else {
            return serde_json::json!({"error": format!("class not found: {name}")});
        };
        let scb_one = engine_scb::ScbFile {
            version: scb.version,
            classes: vec![c.clone()],
        };
        assets_decompile::decompile(&scb_one)
    } else {
        assets_decompile::decompile(scb)
    };
    serde_json::json!({"source": source})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/state.campaign` for `test_support::fresh_engine()`: one placeholder
    /// mission parked on the Sherwood HQ, nothing offered, nothing committed.
    fn fresh_engine_campaign() -> serde_json::Value {
        serde_json::json!({
            "current_mission": 0,
            "accessible_mission_indices": [],
            "next_mission_idx": null,
            "suggested_choice": null,
            "complete": false,
            "mission_count": 1,
            "completed_mission_count": 0,
            "awaiting_choice": false,
            "sherwood_mission_idx": 0,
        })
    }

    #[test]
    fn state_and_script_diagnostics_preserve_wire_shapes_without_mutation() {
        let (mut engine, assets) = robin_engine::test_support::fresh_engine();
        engine.test_set_frame_counter(42);
        let before = engine.encode_native_snapshot();
        assert_eq!(
            snapshot_state(&engine, &assets, None, None, None),
            serde_json::json!({
                "frame": 42, "map": engine.mission_map_name(), "replay": null,
                "multiplayer": null, "campaign": fresh_engine_campaign(),
            })
        );
        assert_eq!(
            snapshot_state(
                &engine,
                &assets,
                Some(ReplayStatus {
                    frame: 3,
                    total: 9,
                    paused: true
                }),
                None,
                None
            ),
            serde_json::json!({"frame": 42, "map": engine.mission_map_name(),
                "replay": {"frame": 3, "total": 9, "paused": true, "checkpoint_seek": true},
                "multiplayer": null, "campaign": fresh_engine_campaign(),})
        );
        assert_eq!(
            snapshot_script(&engine),
            serde_json::json!({"loaded": false})
        );
        assert_eq!(
            decompile_script(&engine, None),
            serde_json::json!({"error": "no mission script loaded"})
        );
        assert_eq!(engine.encode_native_snapshot(), before);
    }

    #[test]
    fn state_reports_the_admitted_multiplayer_session() {
        use robin_engine::game_operation::GameCode;
        use robin_engine::player_command::PlayerId;

        let (mut engine, assets) = robin_engine::test_support::fresh_engine();
        engine.test_set_frame_counter(42);
        let mut transport = crate::host::HostTransport::default();
        transport.install_session(
            crate::multiplayer::NetChannels::new().0,
            PlayerId::HOST,
            "Dem_Lei_MP".into(),
            7,
            robin_engine::engine::SimConfig {
                coop: robin_engine::coop::CoopRules {
                    players: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        );
        let session = SessionFacts {
            admission: crate::game_session::MultiplayerAdmission::HostWaitingForBegin,
            begin_sim_frame: Some(133),
            last_compared_hash_frame: Some(50),
            desync_count: 1,
            final_operation: GameCode::Quit,
        };

        assert_eq!(
            snapshot_state(&engine, &assets, None, Some(&transport), Some(session)),
            serde_json::json!({
                "frame": 42,
                "map": engine.mission_map_name(),
                "replay": null,
                "multiplayer": {
                    "local_seat": 0,
                    "expected_players": 2,
                    "admission": "host_waiting_for_begin",
                    "begin_sim_frame": 133,
                    "pending_transition": null,
                    "last_compared_hash_frame": 50,
                    "desync_count": 1,
                    "final_operation": "quit",
                    "connect_string": null,
                },
                "campaign": fresh_engine_campaign(),
            })
        );
    }

    #[test]
    fn state_reports_the_prepared_snapshot_transition() {
        use robin_engine::game_operation::GameCode;
        use robin_engine::multiplayer::{MultiplayerSessionId, SnapshotTransitionId};

        let (engine, assets) = robin_engine::test_support::fresh_engine();
        let mut transport = crate::host::HostTransport::default();
        transport.install_session(
            crate::multiplayer::NetChannels::new().0,
            robin_engine::player_command::PlayerId::HOST,
            "Dem_Lei_MP".into(),
            7,
            robin_engine::engine::SimConfig::default(),
            None,
        );
        let id = SnapshotTransitionId {
            session_id: MultiplayerSessionId([9; 32]),
            sequence: 2,
        };
        transport.prepare_snapshot_transition(crate::host::PendingSnapshotTransition::new(
            id,
            crate::host::PendingSnapshotTransitionPayload::CampaignExit {
                exit_code: GameCode::LevelFailed,
                engine: None,
            },
            0,
        ));
        let state = snapshot_state(
            &engine,
            &assets,
            None,
            Some(&transport),
            Some(SessionFacts {
                admission: crate::game_session::MultiplayerAdmission::Running,
                begin_sim_frame: Some(0),
                last_compared_hash_frame: None,
                desync_count: 0,
                final_operation: GameCode::LevelFailed,
            }),
        );
        assert_eq!(
            state["multiplayer"]["pending_transition"],
            serde_json::json!({
                "id": serde_json::to_value(id).unwrap(),
                "payload": {"CampaignExit": "level_failed"},
                "awaiting": [],
            })
        );
    }

    /// A fixed, host-authoritative campaign: the game is back on the Sherwood
    /// map with two field missions offered and no next mission committed yet.
    /// Built from the engine's own types so the test pins the exact
    /// `/state.campaign` wire shape without licensed data or log text.
    fn campaign_fixture() -> (Engine, LevelAssets) {
        use robin_engine::campaign::Campaign;
        use robin_engine::mission::{Mission, MissionStatus};
        use robin_engine::profiles::{MissionProfile, MissionType};

        let mut assets = LevelAssets::new();
        let profiles = std::sync::Arc::make_mut(&mut assets.profile_manager);
        profiles.missions.clear();
        profiles.missions.push(MissionProfile {
            id: 1,
            mission_name: "Sherwood".into(),
            mission_type: MissionType::Hq,
            ..Default::default()
        });
        profiles.missions.push(MissionProfile {
            id: 0x3141,
            mission_name: "Field One".into(),
            mission_type: MissionType::Historical,
            ..Default::default()
        });
        profiles.missions.push(MissionProfile {
            id: 0x4948,
            mission_name: "H12".into(),
            mission_type: MissionType::Historical,
            ..Default::default()
        });

        let campaign = Campaign {
            missions: (0..3)
                .map(|idx| Mission {
                    profile_idx: Some(idx as u32),
                    status: MissionStatus::Available,
                    ..Mission::new()
                })
                .collect(),
            accessible_mission_indices: vec![1, 2],
            current_mission_idx: Some(0),
            next_mission_idx: None,
            ..Default::default()
        };
        let engine = Engine::new_for_test(800.0, 600.0, campaign, &mut assets)
            .expect("construct campaign fixture engine");
        (engine, assets)
    }

    #[test]
    fn snapshot_state_publishes_host_campaign_facts() {
        let (engine, assets) = campaign_fixture();

        // No transport: this process is the lone authoritative campaign owner,
        // so `/state` must carry the game-derived campaign facts, not a guess.
        let state = snapshot_state(&engine, &assets, None, None, None);
        assert_eq!(
            state["campaign"],
            serde_json::json!({
                "current_mission": 0,
                "accessible_mission_indices": [1, 2],
                "next_mission_idx": null,
                "suggested_choice": 1,
                "complete": false,
                "mission_count": 3,
                "completed_mission_count": 0,
                "awaiting_choice": true,
                "sherwood_mission_idx": 0,
            })
        );
    }

    #[test]
    fn snapshot_state_publishes_the_games_sherwood_index() {
        let (engine, assets) = campaign_fixture();
        let expected = engine.campaign().get_sherwood_mission_idx();
        let state = snapshot_state(&engine, &assets, None, None, None);
        assert_eq!(state["campaign"]["sherwood_mission_idx"], expected);
    }

    #[test]
    fn snapshot_state_does_not_publish_campaign_to_a_peer() {
        use robin_engine::game_operation::GameCode;
        use robin_engine::player_command::PlayerId;

        let (engine, assets) = campaign_fixture();
        let mut transport = crate::host::HostTransport::default();
        transport.install_session(
            crate::multiplayer::NetChannels::new().0,
            PlayerId(1),
            "Dem_Lei_MP".into(),
            7,
            robin_engine::engine::SimConfig::default(),
            None,
        );
        let state = snapshot_state(
            &engine,
            &assets,
            None,
            Some(&transport),
            Some(SessionFacts {
                admission: crate::game_session::MultiplayerAdmission::Running,
                begin_sim_frame: None,
                last_compared_hash_frame: None,
                desync_count: 0,
                final_operation: GameCode::LevelInProgress,
            }),
        );

        // The key is always on the wire; a peer's value is explicitly null
        // rather than a second, competing campaign source.
        assert!(state.get("campaign").is_some());
        assert!(state["campaign"].is_null());
    }

    /// The deployment surface names each candidate's owning seat, the coop
    /// control, and the script-admitted team — the facts a driver needs to
    /// compose only from host-controllable PCs.
    ///
    /// H40 mission 22: PC 66 was seat 1's coop-assigned PC; the host's
    /// `SelectPc` is rejected by `coop_can_select` under Assigned control
    /// and the script's selection view is host-seat only, so the PC never
    /// arrived and `StartMission` never enabled. The owning seat is derived
    /// exactly as the game assigns coop PCs: the seat whose
    /// `assigned_character` is this PC (`initialize_coop_party`), never a
    /// pc_id range.
    #[test]
    fn deployment_publishes_owning_seat_control_and_admitted_team() {
        use robin_engine::campaign::{Campaign, PcDescription};
        use robin_engine::coop::{CharacterControl, CoopRules};
        use robin_engine::element::{ActorPc, ElementData, ElementKind, Entity};
        use robin_engine::engine::SeatState;
        use robin_engine::mission::{Mission, MissionStatus};
        use robin_engine::player_command::PlayerId;
        use robin_engine::profiles::{CharacterProfileIdx, MissionProfile, MissionType};

        let mut assets = LevelAssets::new();
        let profiles = std::sync::Arc::make_mut(&mut assets.profile_manager);
        profiles.missions.clear();
        profiles.missions.push(MissionProfile {
            mission_type: MissionType::Hq,
            ..Default::default()
        });
        profiles.missions.push(MissionProfile {
            mission_type: MissionType::Historical,
            number_of_beam_mes: 2,
            required_character_indices: vec![7],
            ..Default::default()
        });

        let campaign = Campaign {
            missions: (0..2)
                .map(|idx| Mission {
                    profile_idx: Some(idx),
                    status: MissionStatus::Available,
                    ..Mission::new()
                })
                .collect(),
            accessible_mission_indices: vec![1],
            current_mission_idx: Some(0),
            next_mission_idx: Some(1),
            characters: (0..3)
                .map(|_| PcDescription {
                    character_profile_idx: Some(CharacterProfileIdx(7)),
                    instanced: true,
                    ..Default::default()
                })
                .collect(),
            mission_team_indices: vec![0],
            ..Default::default()
        };
        let sim_config = engine_api::SimConfig {
            coop: CoopRules {
                campaign: true,
                players: 2,
                control: CharacterControl::Assigned,
                assignments: [0, 1, 2, 3, 4],
                ..Default::default()
            },
            // Empty LevelAssets registers no mission program, so the engine
            // must not try to load one (the pattern every other empty-assets
            // fixture uses).
            script_enabled: false,
            ..Default::default()
        };
        let mut engine = Engine::new_for_test_with_simulation(
            800.0,
            600.0,
            campaign,
            &mut assets,
            0,
            sim_config,
        )
        .expect("construct deployment fixture engine");

        // Three PCs in roster order; seat 0 owns the first, seat 1 the
        // second (the coop-assigned shape), the third belongs to no seat.
        // Each PC carries the roster's character profile so the test-entity
        // backfill claims the seeded campaign descriptions above instead of
        // extending the roster with profile-0 entries.
        let mut pc_ids = Vec::new();
        for _ in 0..3 {
            let mut element = ElementData::default();
            element.kind = ElementKind::ActorPc;
            element.active = true;
            pc_ids.push(engine.test_add_entity(Entity::Pc(ActorPc {
                element,
                actor: Default::default(),
                human: Default::default(),
                pc: robin_engine::element::PcData {
                    profile_index: CharacterProfileIdx(7),
                    ..Default::default()
                },
            })));
        }
        let host = engine.test_add_entity(Entity::Pc(ActorPc {
            element: {
                let mut element = ElementData::default();
                element.kind = ElementKind::ActorPc;
                element.active = true;
                element
            },
            actor: Default::default(),
            human: Default::default(),
            pc: robin_engine::element::PcData {
                profile_index: CharacterProfileIdx(7),
                ..Default::default()
            },
        }));
        engine.test_set_seat_assignment(0, Some(pc_ids[0]));
        engine.test_set_seat_assignment(1, Some(pc_ids[1]));

        let deployment = sherwood_deployment(&engine, &assets, PlayerId::HOST)
            .expect("the fixture sits at the HQ with a committed mission");
        assert_eq!(deployment["control"], "Assigned");
        assert_eq!(deployment["mission_team_indices"], serde_json::json!([0]));
        let by_pc_id = |pc_id: u32| {
            deployment["candidates"]
                .as_array()
                .expect("candidates is an array")
                .iter()
                .find(|candidate| candidate["pc_id"] == pc_id)
                .expect("candidate published")
        };
        assert_eq!(
            by_pc_id(pc_ids[0].index())["owning_seat"],
            serde_json::json!(0)
        );
        assert_eq!(
            by_pc_id(pc_ids[1].index())["owning_seat"],
            serde_json::json!(1),
            "the coop-assigned PC names seat 1, derived from assigned_character"
        );
        assert_eq!(
            by_pc_id(pc_ids[2].index())["owning_seat"],
            serde_json::Value::Null,
            "a PC no seat owns it publishes null, never a guessed seat"
        );
        assert_eq!(
            by_pc_id(host.index())["owning_seat"],
            serde_json::Value::Null
        );
        let _ = SeatState::default();
        debug_assert!(engine.seat(PlayerId(1)).is_some());
    }

    #[test]
    fn console_response_keeps_existing_wire_text_and_variants() {
        use engine_api::FrameConsoleResponse as R;
        assert_eq!(
            frame_console_response_to_json(R::Unknown),
            serde_json::json!({"kind": "unknown"})
        );
        assert_eq!(
            frame_console_response_to_json(R::Ok("done".into())),
            serde_json::json!({"kind": "ok", "message": "done"})
        );
        assert_eq!(
            frame_console_response_to_json(R::NotImplemented("X".into())),
            serde_json::json!({"kind": "not_implemented", "command": "X"})
        );
        assert_eq!(
            frame_console_response_to_json(R::DeityInvoked),
            serde_json::json!({"kind": "host_followup", "variant": "DeityInvoked"})
        );
    }
}
