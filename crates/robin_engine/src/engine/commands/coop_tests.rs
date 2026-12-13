//! Exhaustive authorization matrix for [`PlayerCommand`].
//!
//! Every variant gets exactly one row. The sample payload names the ids the
//! ownership gate is allowed to look at, and [`Expected`] says which
//! ownership state must flip the verdict:
//!
//! - [`Expected::Any`] - the verdict never depends on ownership.
//! - [`Expected::Payload`] - every PC named by the payload must be selectable.
//! - [`Expected::Recording`] - the macro-recording set must be selectable.
//! - [`Expected::PayloadAndRecording`] - both of the above.
//!
//! Samples deliberately pass foreign ids for targets, protectees, soldiers
//! and beggars: those fields must never be run through the ownership check.
//! A new variant fails `matrix_covers_every_variant` until it gets a row.

use super::*;
use crate::achievement::{AchievementRunContext, AchievementUnlockPolicy};
use crate::campaign_history::MissionAttemptKey;
use crate::coop::CharacterControl;
use crate::coordinates::{MapPoint, MapVec, ScreenPoint, ScreenSize, WorldPoint3D};
use crate::diplomacy::Relationship;
use crate::element::{Command, Posture};
use crate::engine::EngineStateRequest;
use crate::engine::test_support::actors::make_test_pc;
use crate::game_operation::{GameCode, MissionResult};
use crate::gameplay_config::ItemGameplayConfig;
use crate::player_command::{DialogResult, GestureQuality, ModalKind, QueuedQuickActionCommand};
use crate::player_profile::DifficultyLevel;
use crate::profiles::Action;
use crate::sector_production::Type as ProductionType;
use crate::sequence::Field;
use crate::tactical_control::{CombatStance, TacticalFormation};
use crate::trading::TradeQuantity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
    /// Allowed for every seat and ownership state.
    Any,
    /// Allowed only when every PC the sample names is selectable.
    Payload,
    /// Allowed only when the macro-recording set is selectable.
    Recording,
    /// Both of the above.
    PayloadAndRecording,
}

#[derive(Clone, Copy)]
struct Ids {
    owned: EntityId,
    foreign: EntityId,
}

fn engine_with(control: CharacterControl) -> EngineInner {
    let mut engine = EngineInner::new();
    engine.control.sim_config.coop.control = control;
    engine
}

fn spawn_ids(engine: &mut EngineInner) -> Ids {
    let owned = engine.add_test_entity(make_test_pc(Posture::Upright));
    let foreign = engine.add_test_entity(make_test_pc(Posture::Upright));
    Ids { owned, foreign }
}

fn assert_matrix(engine: &EngineInner, ids: Ids, allowed: impl Fn(Expected) -> bool) {
    for (command, expected) in matrix(ids) {
        assert_eq!(
            engine.coop_command_authorized(0, &command),
            allowed(expected),
            "expected {expected:?} for {command:?}"
        );
    }
}

/// One row per `PlayerCommand`, in declaration order.
fn matrix(ids: Ids) -> Vec<(PlayerCommand, Expected)> {
    use PlayerCommand::*;
    let Ids { owned, foreign } = ids;
    vec![
        (Noop, Expected::Any),
        (ScriptKeyPressed { virtual_key: 0 }, Expected::Any),
        (
            GroupMove {
                actors: vec![owned],
                destination: MapPoint::ZERO,
                running: false,
                show_marker: false,
                goal_override: None,
                goal_sector_index_override: None,
                door_route_override: None,
                recorded_gate_routes: Vec::new(),
                recorded_failed_gate_routes: Vec::new(),
            },
            Expected::Payload,
        ),
        (StopPc { pc_id: owned }, Expected::Payload),
        (
            LaunchInteraction {
                actor: owned,
                target: foreign,
                command: Command::Point,
                running: false,
            },
            Expected::Payload,
        ),
        (
            LaunchGroundTarget {
                actor: owned,
                target_pos: WorldPoint3D::ZERO,
                command: Command::ThrowPurse,
                target_field: Field::PurseTarget,
                titbit_layer: 0,
            },
            Expected::Payload,
        ),
        (
            LaunchSelfAbility {
                actor: owned,
                command: Command::Point,
            },
            Expected::Payload,
        ),
        (
            LaunchScrollRead {
                actor: owned,
                target: foreign,
                running: false,
            },
            Expected::Payload,
        ),
        (
            EnterSwordfight {
                actor: owned,
                target: foreign,
                running: false,
            },
            Expected::Payload,
        ),
        (
            SwordStrikeCmd {
                actor: owned,
                target: foreign,
                command: Command::HitCmd,
                composite: None,
                gesture_quality: GestureQuality::PERFECT,
                with_seek: false,
                seek_distance: None,
            },
            Expected::Payload,
        ),
        (
            SetPrincipalOpponent {
                actor: owned,
                opponent_id: foreign,
            },
            Expected::Payload,
        ),
        (
            SelectAction {
                pc_id: owned,
                action_index: 0,
            },
            Expected::Payload,
        ),
        (
            SelectResolvedAction {
                pc_id: owned,
                action: Action::NoAction,
            },
            Expected::Payload,
        ),
        (
            SelectPlannedAction {
                pc_id: owned,
                action: Action::NoAction,
            },
            Expected::Payload,
        ),
        (
            SelectPlannedShieldProtected {
                actor: owned,
                protected_pc: foreign,
            },
            Expected::Payload,
        ),
        (CancelPlannedAction, Expected::Any),
        (CancelAction { pc_id: owned }, Expected::Payload),
        (UnselectAllActions, Expected::Any),
        (MouseRightDown, Expected::Any),
        (MouseRightUp, Expected::Any),
        (ClearShootList { pc_id: owned }, Expected::Payload),
        (
            DropAmmo {
                pc_id: owned,
                action_id: 0,
                amount: 1,
            },
            Expected::Payload,
        ),
        (
            DropAleAt {
                actor: owned,
                target_pos: MapPoint::ZERO,
                running: false,
                already_authorized: false,
                goal_override: None,
                goal_sector_index_override: None,
                recorded_gate_path: None,
            },
            Expected::Payload,
        ),
        (
            ShieldSelectProtected {
                actor: owned,
                protected_pc: foreign,
            },
            Expected::Payload,
        ),
        (
            RaiseShieldWithDanger {
                actor: owned,
                protected_pc: foreign,
                danger_point: WorldPoint3D::ZERO,
                danger_point_layer: 0,
            },
            Expected::Payload,
        ),
        (CrouchDown, Expected::Any),
        (StandUp, Expected::Any),
        (
            SelectPc {
                pc_id: foreign,
                append: false,
            },
            Expected::Any,
        ),
        (TogglePcSelection { pc_id: foreign }, Expected::Any),
        (UnselectPc { pc_id: foreign }, Expected::Any),
        (
            BoxSelect {
                pt1: MapPoint::ZERO,
                pt2: MapPoint::ZERO,
                shift: false,
            },
            Expected::Any,
        ),
        (
            BoxUnselect {
                pt1: MapPoint::ZERO,
                pt2: MapPoint::ZERO,
            },
            Expected::Any,
        ),
        (SelectAllPcs, Expected::Any),
        (UnselectAllPcs, Expected::Any),
        (AssignQuickGroup { index: 0 }, Expected::Any),
        (RecallQuickGroup { index: 0 }, Expected::Any),
        (
            SelectByPortrait {
                portrait_index: 0,
                append: false,
            },
            Expected::Any,
        ),
        (
            SelectTacticalUnits {
                soldiers: vec![foreign],
                append: false,
            },
            Expected::Any,
        ),
        (
            BoxSelectTacticalUnits {
                pt1: MapPoint::ZERO,
                pt2: MapPoint::ZERO,
                shift: false,
            },
            Expected::Any,
        ),
        (ClearTacticalSelection, Expected::Any),
        (PinTacticalSelection, Expected::Any),
        (UnpinTacticalGroup { group_id: 0 }, Expected::Any),
        (
            SelectTacticalGroup {
                group_id: 0,
                append: false,
            },
            Expected::Any,
        ),
        (PageTacticalPortraits { delta: 0 }, Expected::Any),
        (
            MoveTacticalUnits {
                soldiers: vec![foreign],
                destination: MapPoint::ZERO,
                running: false,
                formation: TacticalFormation::Line,
            },
            Expected::Any,
        ),
        (
            SetCombatStance {
                soldiers: vec![foreign],
                stance: CombatStance::Aggressive,
            },
            Expected::Any,
        ),
        (
            SetTacticalFormation {
                soldiers: vec![foreign],
                formation: TacticalFormation::Line,
            },
            Expected::Any,
        ),
        (
            SetTacticalPatrol {
                soldiers: vec![foreign],
                destination: MapPoint::ZERO,
                formation: TacticalFormation::Line,
            },
            Expected::Any,
        ),
        (
            SetTacticalFollow {
                soldiers: vec![foreign],
                hero: owned,
                formation: TacticalFormation::Line,
            },
            Expected::Any,
        ),
        (ReleaseTacticalControl, Expected::Any),
        (Unhorse { target: foreign }, Expected::Any),
        (ResetComa { pc_id: owned }, Expected::Payload),
        (SendReinforcement { pc_id: owned }, Expected::Payload),
        (MakePcFast { pc_id: owned }, Expected::Payload),
        (MakePcSlow { pc_id: owned }, Expected::Payload),
        (MakePcUpright { pc_id: owned }, Expected::Payload),
        (MakePcCrouched { pc_id: owned }, Expected::Payload),
        (ChangeState(EngineStateRequest::LockerOn), Expected::Any),
        (SetFastForward, Expected::Any),
        (StopRecordingMacro, Expected::Recording),
        (
            StartMacro {
                pc: Some(owned),
                slot: 0,
            },
            Expected::PayloadAndRecording,
        ),
        (
            DeleteMacro {
                pc: Some(owned),
                slot: 0,
            },
            Expected::PayloadAndRecording,
        ),
        (
            StartRecordingMacro {
                pc: Some(owned),
                slot: 0,
            },
            Expected::PayloadAndRecording,
        ),
        (ChangeQaMemory { slot: 0 }, Expected::Recording),
        (
            QueueQuickAction {
                action: Action::NoAction,
                command: QueuedQuickActionCommand::LaunchSelfAbility {
                    actor: owned,
                    command: Command::Point,
                },
            },
            Expected::Payload,
        ),
        (MakeQueuedActionFast { pc_id: owned }, Expected::Payload),
        (SetLockAlt(true), Expected::Any),
        (KeyControl, Expected::Any),
        (KeyReleaseControl, Expected::Any),
        (
            PerformOrientation {
                mouse_map: MapPoint::ZERO,
            },
            Expected::Any,
        ),
        // OPEN (RH-027): names a PC, but the design keeps today's verdict
        // until the ticket's open verdicts are answered.
        (
            PerformResolvedOrientation {
                pc_id: owned,
                action: Action::Bow,
                mouse_map: MapPoint::ZERO,
                target: WorldPoint3D::ZERO,
            },
            Expected::Any,
        ),
        (SetGoldenEyeMode { on: true }, Expected::Any),
        (SetMenToBlazonConversionMode { on: true }, Expected::Any),
        (
            RegisterPeasantName {
                name: String::new(),
            },
            Expected::Any,
        ),
        (
            DispatchStartupMessage {
                msg: 0,
                arg1: 0,
                arg2: 0,
            },
            Expected::Any,
        ),
        (RevealAllBlips, Expected::Any),
        (
            CampaignSelectNextMission { mission_idx: None },
            Expected::Any,
        ),
        (CampaignSwapPendingToAccessibleMissions, Expected::Any),
        (CampaignHarvestProductionSectorState, Expected::Any),
        (
            CampaignSellProductionItem {
                request_id: 0,
                prod_type: ProductionType::MakeArrow,
                quantity: TradeQuantity::One,
            },
            Expected::Any,
        ),
        (CampaignConvertSelectedPeasantsToBlazons, Expected::Any),
        (
            ApplyQuitMissionUpdates {
                exit_code: GameCode::LevelInProgress,
                difficulty: DifficultyLevel::Medium,
                completed_at_unix_seconds: None,
                campaign_run_nonce: None,
            },
            Expected::Any,
        ),
        (QuitMissionRequested, Expected::Any),
        (
            ForceMissionEnd {
                result: MissionResult::Won,
            },
            Expected::Any,
        ),
        (
            TeleportSelectedToPoint {
                dest: MapPoint::ZERO,
                layer: 0,
                sector: None,
                target_frame: None,
            },
            Expected::Any,
        ),
        (
            MinimapResize {
                base: ScreenPoint::ZERO,
                corner_size: ScreenSize::ZERO,
            },
            Expected::Any,
        ),
        (
            MinimapMouseDown {
                click_pt: ScreenPoint::ZERO,
                continuing_drag: false,
            },
            Expected::Any,
        ),
        (
            MinimapMouseMove {
                mouse_pt: ScreenPoint::ZERO,
                left_mouse_down: false,
                continuing_drag: false,
            },
            Expected::Any,
        ),
        (MinimapMouseUp { on_minimap: false }, Expected::Any),
        (
            CenterCameraOnPoint {
                point: MapPoint::ZERO,
            },
            Expected::Any,
        ),
        (MinimapRightClick, Expected::Any),
        (MinimapToggle, Expected::Any),
        (SelectFollowElement { entity_id: None }, Expected::Any),
        (SetAmountOfSpeaking { amount: 0 }, Expected::Any),
        (SetFixHardReactionTimes { enabled: true }, Expected::Any),
        (SetUnbindingEnabled { enabled: true }, Expected::Any),
        (SetSherwoodTrading { enabled: true }, Expected::Any),
        (SetDiplomacyEnabled { enabled: true }, Expected::Any),
        (SetNpcFactionWars { enabled: true }, Expected::Any),
        (
            SetDiplomacyRelationship {
                first: 0,
                second: 1,
                relationship: Relationship::Neutral,
            },
            Expected::Any,
        ),
        // OPEN (RH-027): names a PC, but the design keeps today's verdict
        // until the ticket's open verdicts are answered.
        (
            HeroSpeak {
                pc_id: owned,
                expression: 0,
            },
            Expected::Any,
        ),
        (
            ModalDismiss {
                kind: ModalKind::SherwoodReport,
                result: DialogResult::Completed,
            },
            Expected::Any,
        ),
        (
            ConnectSeat {
                player_id: PlayerId::HOST,
                nickname: String::new(),
            },
            Expected::Any,
        ),
        (
            DisconnectSeat {
                player_id: PlayerId::HOST,
            },
            Expected::Any,
        ),
        (BeggarDontTalkStamp { beggar_id: foreign }, Expected::Any),
        (SetReusableCloaks { enabled: true }, Expected::Any),
        (
            SetCleanHandsNpcKillsInvalidate { enabled: true },
            Expected::Any,
        ),
        (
            SetItemGameplayConfig {
                config: ItemGameplayConfig::classic(),
            },
            Expected::Any,
        ),
        (SetNoiseDistractionFeedback { enabled: true }, Expected::Any),
        (SetTimedMissionsEnabled { enabled: true }, Expected::Any),
        (SetDynamicAmbienceEnabled { enabled: true }, Expected::Any),
        (
            SetCombatGestureRules {
                more_combat_gestures: false,
                gesture_quality_damage: false,
            },
            Expected::Any,
        ),
        (SetFogOfWar { enabled: true }, Expected::Any),
        (
            DirectMove {
                actors: vec![owned],
                direction: MapVec::ZERO,
                running: false,
            },
            Expected::Payload,
        ),
        (
            SetExcludeStartingDeadSoldiersFromPreservedLives { enabled: true },
            Expected::Any,
        ),
        (
            SetExcludeRequiredKillsFromPreservedLives { enabled: true },
            Expected::Any,
        ),
        (
            SetKeepMovingInCombat {
                pcs: vec![foreign],
                enabled: true,
            },
            Expected::Any,
        ),
        (
            SetAutoLoot {
                pcs: vec![foreign],
                enabled: true,
            },
            Expected::Any,
        ),
        (
            CampaignPurchasePerk {
                character_idx: 0,
                perk: Perk::KeepMovingInCombat,
            },
            Expected::Any,
        ),
        (
            SetNoFriendlyFireDamage {
                pcs: vec![foreign],
                enabled: true,
            },
            Expected::Any,
        ),
        (
            SetNoFriendlyFireKnockback {
                pcs: vec![foreign],
                enabled: true,
            },
            Expected::Any,
        ),
        (SetExtraGuards { enabled: true }, Expected::Any),
        (
            SetCoopPause {
                paused: true,
                frame: 0,
                decision_id: 0,
            },
            Expected::Any,
        ),
        // OPEN (RH-027): names a PC, but the design keeps today's verdict
        // until the ticket's open verdicts are answered.
        (ReseedSelectionHulk { pc_id: owned }, Expected::Any),
        (
            CampaignPurchaseSkill {
                character_idx: 0,
                node: SkillNode::FleetFooted,
            },
            Expected::Any,
        ),
        (
            AttestMissionAchievementResults {
                key: MissionAttemptKey {
                    campaign_run_id: 0,
                    sequence: 0,
                },
                policy: AchievementUnlockPolicy::default(),
                context: AchievementRunContext::default(),
            },
            Expected::Any,
        ),
        (HarnessScriptedWin, Expected::Any),
        (AcknowledgePseudoMissionDebrief, Expected::Any),
    ]
}

#[test]
fn actor_payload_and_queued_payload_cannot_bypass_assignment() {
    let mut engine = EngineInner::new();
    let first = engine.add_test_entity(make_test_pc(crate::element::Posture::Upright));
    let other = engine.add_test_entity(make_test_pc(crate::element::Posture::Upright));
    engine.control.sim_config.coop.control = CharacterControl::Assigned;
    engine.players.seats[0].assigned_character = Some(first);
    assert!(engine.coop_command_authorized(0, &PlayerCommand::StopPc { pc_id: first }));
    assert!(!engine.coop_command_authorized(0, &PlayerCommand::StopPc { pc_id: other }));
    let queued = PlayerCommand::QueueQuickAction {
        action: crate::profiles::Action::Whistle,
        command: crate::player_command::QueuedQuickActionCommand::LaunchSelfAbility {
            actor: other,
            command: crate::element::Command::Point,
        },
    };
    assert!(!engine.coop_command_authorized(0, &queued));
}

#[test]
fn matrix_covers_every_variant() {
    let mut engine = EngineInner::new();
    let ids = spawn_ids(&mut engine);
    let distinct: std::collections::HashSet<_> = matrix(ids)
        .iter()
        .map(|(command, _)| std::mem::discriminant(command))
        .collect();
    assert_eq!(
        distinct.len(),
        <PlayerCommand as strum::VariantNames>::VARIANTS.len(),
        "every PlayerCommand variant needs exactly one matrix row"
    );
}

#[test]
fn matrix_allows_owned_payloads() {
    let mut engine = engine_with(CharacterControl::Assigned);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = Some(ids.owned);
    engine.players.qa_recording_for = vec![ids.owned];
    assert_matrix(&engine, ids, |_| true);
}

#[test]
fn matrix_refuses_foreign_payloads() {
    let mut engine = engine_with(CharacterControl::Assigned);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = None;
    engine.players.qa_recording_for = vec![ids.foreign];
    assert_matrix(&engine, ids, |expected| expected == Expected::Any);
}

#[test]
fn recording_set_stays_gated_when_the_named_pc_is_owned() {
    let mut engine = engine_with(CharacterControl::Assigned);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = Some(ids.owned);
    engine.players.qa_recording_for = vec![ids.foreign];
    assert_matrix(&engine, ids, |expected| {
        matches!(expected, Expected::Any | Expected::Payload)
    });
}

#[test]
fn exclusive_keeps_another_seats_selection_out() {
    let mut engine = engine_with(CharacterControl::Exclusive);
    let ids = spawn_ids(&mut engine);
    let seat = engine.ensure_seat(PlayerId(1));
    engine.players.seats[seat].connected = true;
    engine.players.seats[seat].selection = vec![ids.foreign];
    assert!(!engine.coop_command_authorized(0, &PlayerCommand::StopPc { pc_id: ids.foreign }));
    assert!(engine.coop_command_authorized(0, &PlayerCommand::StopPc { pc_id: ids.owned }));
}

#[test]
fn group_move_rejects_one_foreign_actor() {
    let mut engine = engine_with(CharacterControl::Assigned);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = Some(ids.owned);
    let group_move = PlayerCommand::GroupMove {
        actors: vec![ids.owned, ids.foreign],
        destination: MapPoint::ZERO,
        running: false,
        show_marker: false,
        goal_override: None,
        goal_sector_index_override: None,
        door_route_override: None,
        recorded_gate_routes: Vec::new(),
        recorded_failed_gate_routes: Vec::new(),
    };
    assert!(!engine.coop_command_authorized(0, &group_move));
    let direct_move = PlayerCommand::DirectMove {
        actors: vec![ids.owned, ids.foreign],
        direction: MapVec::ZERO,
        running: false,
    };
    assert!(!engine.coop_command_authorized(0, &direct_move));
}

#[test]
fn shared_control_short_circuits_every_variant() {
    let mut engine = engine_with(CharacterControl::Shared);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = None;
    engine.players.qa_recording_for = vec![ids.foreign];
    assert_matrix(&engine, ids, |_| true);
}

#[test]
fn macro_recording_gate_dominates_a_named_owned_pc() {
    let mut engine = engine_with(CharacterControl::Assigned);
    let ids = spawn_ids(&mut engine);
    engine.players.seats[0].assigned_character = Some(ids.owned);
    engine.players.qa_recording_for = vec![ids.foreign];
    let start = PlayerCommand::StartMacro {
        pc: Some(ids.owned),
        slot: 0,
    };
    assert!(!engine.coop_command_authorized(0, &start));
}
