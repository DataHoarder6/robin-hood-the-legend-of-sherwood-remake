//! Player command dispatch — applies [`PlayerCommand`]s to the engine.
//!
//! This is the single entry point for all player-initiated sim mutations.
//! The input system resolves raw events into commands by reading engine
//! state immutably; this module executes them.
//!
//! Authorization, replay-batch interpretation, preflight and shared macro capture
//! stay here. Domain handlers execute only after that boundary; moving a handler
//! must not move recording into the handler or eagerly drain its queued sequence.

mod combat;
mod interaction;
mod interaction_route;
mod object_use;
mod posture;
mod quick_actions;
mod seat_lifecycle;
mod selection;

use crate::engine::TickCtx;
pub(crate) use interaction_route::command_action_distance_animation;
pub(super) use object_use::is_pc_takable;
pub use object_use::{coin_pickup_target, object_pickup_command};

use super::{CameraDisplayState, EngineInner, LevelAssets};
use crate::campaign::{
    CampaignValue, MAXIMUM_AMULETS_NUMBER, MINIMUM_CLOVERS_AFTER_PURCHASE, PerkPurchaseState,
    SkillNode, perk_purchase_state,
};
use crate::element::{Command, Entity, EntityId};
use crate::pc_status::Perk;
use crate::player_command::{PlayerCommand, PlayerId, PlayerInput};
use crate::titbit::QuickAction;

/// Interpretation of adjacency inside one already-resolved command batch.
///
/// Live/runtime batches may contain a recursively forwarded selection action,
/// while Original parity traces contain only independently recorded messages:
/// Nested-selection recording includes raw-mouse depth-2 messages
/// but omits the depth-3 restitution emitted by `SelectPc` itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionCommandBatchMode {
    InferNestedSelection,
    #[cfg_attr(not(any(test, feature = "original-parity")), allow(dead_code))]
    IndependentRecordedMessages,
}

#[inline]
fn group_move_actor_accepts_command(actor: EntityId, recorded_failed_routes: &[EntityId]) -> bool {
    !recorded_failed_routes.contains(&actor)
}

/// Quick-action phases authored by a concrete original-game interaction
/// site rather than by the PC's currently selected portrait action.
///
/// These paths all arrive through interaction recording, but their
/// subsequent titbit additions deliberately choose their own phase:
/// Bow input uses the available-bow hint, while the two PC-on-PC
/// contextual player-character clicks use the walk hint.
/// The latter is true even though the acting PC owns Carry or Jump. Untie is
/// the Rust extension and deliberately records under the existing Tie phase.
fn recorded_interaction_quick_phase(command: Command) -> Option<QuickAction> {
    match command {
        Command::ShootBow => Some(QuickAction::BowOk),
        Command::TakeCorpse | Command::ClimbUpOnShoulders => Some(QuickAction::Walk),
        Command::Untie => Some(QuickAction::Tie),
        _ => None,
    }
}

/// Layer passed to the original game's ground-target marker creation.
///
/// The captured command retains the selected layer because the thrown purse
/// itself needs it, but purse-input processing authors its QA marker on
/// literal layer zero. Wasp is the closely related exception that really
/// does use the selected layer; Net also authors literal zero before capture.
fn recorded_ground_target_titbit_layer(command: Command, captured_layer: u16) -> u16 {
    match command {
        Command::ThrowPurse | Command::ThrowNet | Command::ThrowStone => 0,
        _ => captured_layer,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedInteractionIdentityError {
    MissingOrNonPcActor,
    MissingTarget,
}

impl EngineInner {
    /// Rebuild every relationship-derived cache after a runtime diplomacy
    /// edit. No stale opponent/detectable may survive a peace treaty, and a
    /// newly hostile faction must become perceivable without reloading.
    fn reconcile_diplomacy_runtime(&mut self) {
        crate::diplomacy::reconcile_entities(
            &mut self.world.entities,
            &self.mission_domain.diplomacy,
        );
    }

    /// Apply one authoritative command batch with an explicit interpretation
    /// of adjacent selection messages.
    pub(crate) fn apply_frame_commands_with_mode(
        &mut self,
        tcx: TickCtx<'_>,
        commands: &[PlayerInput],
        mode: SelectionCommandBatchMode,
    ) {
        let mut camera = std::mem::take(&mut self.feedback.cutscene_camera.display);
        self.apply_commands_authoritative(tcx, &mut camera, commands, mode);
        self.feedback.cutscene_camera.display = camera;
    }

    /// `pub(super)` so the test-only batch adapters in
    /// `engine::test_support` can drive the same authoritative dispatcher.
    pub(super) fn apply_commands_authoritative(
        &mut self,
        tcx: TickCtx<'_>,
        camera: &mut CameraDisplayState,
        commands: &[PlayerInput],
        mode: SelectionCommandBatchMode,
    ) {
        for (index, inp) in commands.iter().enumerate() {
            if inp.player_id != crate::player_command::PlayerId::HOST
                && inp.command.requires_host_authority()
            {
                tracing::warn!(
                    player_id = ?inp.player_id,
                    command = ?inp.command,
                    "non-host seat cannot mutate host-authoritative session state"
                );
                continue;
            }
            let seat = self.ensure_seat(inp.player_id);
            if !self.reusable_cloak_command_is_authorized(inp, seat) {
                continue;
            }
            let recorded_nested_selection_action = mode
                == SelectionCommandBatchMode::InferNestedSelection
                && matches!(
                    (&inp.command, commands.get(index + 1)),
                    (
                        PlayerCommand::SelectPc {
                            pc_id: selected,
                            append: false,
                        },
                        Some(PlayerInput {
                            player_id,
                            command:
                                PlayerCommand::SelectResolvedAction { pc_id: nested, .. }
                                | PlayerCommand::CancelAction { pc_id: nested },
                        }),
                    ) if *player_id == inp.player_id && selected == nested
                );
            self.apply_command_for_seat_with_replay_context(
                tcx,
                camera,
                seat,
                &inp.command,
                recorded_nested_selection_action,
            );
        }
    }

    /// Whether `seat` may apply `command` under the active co-op control mode.
    ///
    /// The match below is exhaustive on purpose: a new [`PlayerCommand`] must
    /// be classified here before it compiles. The criterion is ownership of PC
    /// simulation state:
    ///
    /// - a command that acts through a PC (the acting PC, every moved actor,
    ///   the named PC of an action-bar command, the macro target and the
    ///   recording set) must pass [`Self::coop_can_select`] for that seat;
    /// - a command that only touches the issuing seat's own state, that seat's
    ///   already ownership-filtered selection, non-PC entities (soldiers,
    ///   beggars), or host-owned presentation is not an ownership decision;
    /// - a host-authoritative command is refused for every non-host seat by
    ///   [`PlayerCommand::requires_host_authority`] or, for `ForceMissionEnd`
    ///   and `HarnessScriptedWin`, by the dispatch arm, so the host's copy has
    ///   no ownership left to test.
    ///
    /// Only PC identities may reach `allowed`: under
    /// [`crate::coop::CharacterControl::Assigned`] [`Self::coop_can_select`] is
    /// false for every non-PC, so gating a target, protectee, opponent or
    /// beggar would break cooperative play.
    fn coop_command_authorized(&self, seat: usize, command: &PlayerCommand) -> bool {
        use PlayerCommand::*;
        if self.control.sim_config.coop.control == crate::coop::CharacterControl::Shared {
            return true;
        }
        let allowed = |id| self.coop_can_select(seat, id);
        match command {
            // ── PC payload: every PC the command acts through must be the
            //    seat's. Targets, opponents and protectees are deliberately
            //    not checked: co-op actions may address another player's PC
            //    or an NPC, and `allowed` rejects non-PCs under Assigned.
            GroupMove { actors, .. } | DirectMove { actors, .. } => {
                actors.iter().copied().all(allowed)
            }
            LaunchInteraction { actor, .. }
            | LaunchGroundTarget { actor, .. }
            | LaunchSelfAbility { actor, .. }
            | LaunchScrollRead { actor, .. }
            | EnterSwordfight { actor, .. }
            | SwordStrikeCmd { actor, .. }
            | SetPrincipalOpponent { actor, .. }
            | SelectPlannedShieldProtected { actor, .. }
            | DropAleAt { actor, .. }
            | ShieldSelectProtected { actor, .. }
            | RaiseShieldWithDanger { actor, .. } => allowed(*actor),
            StopPc { pc_id }
            | SelectAction { pc_id, .. }
            | SelectResolvedAction { pc_id, .. }
            | SelectPlannedAction { pc_id, .. }
            | CancelAction { pc_id }
            | ClearShootList { pc_id }
            | DropAmmo { pc_id, .. }
            | ResetComa { pc_id }
            | SendReinforcement { pc_id }
            | MakePcFast { pc_id }
            | MakePcSlow { pc_id }
            | MakePcUpright { pc_id }
            | MakePcCrouched { pc_id }
            | MakeQueuedActionFast { pc_id } => allowed(*pc_id),

            // ── Macro recording: a named target PC and the whole recording
            //    set must be the seat's ──
            StartMacro { pc, .. } | DeleteMacro { pc, .. } | StartRecordingMacro { pc, .. } => {
                pc.is_none_or(allowed) && self.players.qa_recording_for.iter().copied().all(allowed)
            }
            StopRecordingMacro | ChangeQaMemory { .. } => {
                self.players.qa_recording_for.iter().copied().all(allowed)
            }

            // ── Nested command: the queued payload gets the same decision ──
            QueueQuickAction { command, .. } => {
                self.coop_command_authorized(seat, &command.to_player_command())
            }

            // ── Seat-scoped: mutates only the issuing seat's state, its
            //    already ownership-filtered selection, non-PC units, or
            //    host-owned presentation. No PC ownership decision belongs
            //    here. OPEN (RH-027): PerformResolvedOrientation, HeroSpeak
            //    and ReseedSelectionHulk name a PC; they keep today's verdict
            //    until the ticket's open verdicts are answered.
            Noop
            | ScriptKeyPressed { .. }
            | CancelPlannedAction
            | UnselectAllActions
            | MouseRightDown
            | MouseRightUp
            | CrouchDown
            | StandUp
            | SelectPc { .. }
            | TogglePcSelection { .. }
            | UnselectPc { .. }
            | BoxSelect { .. }
            | BoxUnselect { .. }
            | SelectAllPcs
            | UnselectAllPcs
            | AssignQuickGroup { .. }
            | RecallQuickGroup { .. }
            | SelectByPortrait { .. }
            | SelectTacticalUnits { .. }
            | BoxSelectTacticalUnits { .. }
            | ClearTacticalSelection
            | PinTacticalSelection
            | UnpinTacticalGroup { .. }
            | SelectTacticalGroup { .. }
            | PageTacticalPortraits { .. }
            | MoveTacticalUnits { .. }
            | SetCombatStance { .. }
            | SetTacticalFormation { .. }
            | SetTacticalPatrol { .. }
            | SetTacticalFollow { .. }
            | ChangeState(..)
            | SetFastForward
            | SetLockAlt(..)
            | KeyControl
            | KeyReleaseControl
            | PerformOrientation { .. }
            | PerformResolvedOrientation { .. }
            | HeroSpeak { .. }
            | TeleportSelectedToPoint { .. }
            | MinimapResize { .. }
            | MinimapMouseDown { .. }
            | MinimapMouseMove { .. }
            | MinimapMouseUp { .. }
            | CenterCameraOnPoint { .. }
            | MinimapRightClick
            | MinimapToggle
            | SelectFollowElement { .. }
            | BeggarDontTalkStamp { .. }
            | ReseedSelectionHulk { .. } => true,

            // ── Host-authoritative: requires_host_authority (or the dispatch
            //    arm for ForceMissionEnd / HarnessScriptedWin) refuses every
            //    non-host copy. The host's own copy has no PC ownership left
            //    to test, and some of these address PCs the host does not
            //    control.
            ReleaseTacticalControl
            | SetGoldenEyeMode { .. }
            | SetMenToBlazonConversionMode { .. }
            | RegisterPeasantName { .. }
            | DispatchStartupMessage { .. }
            | RevealAllBlips
            | CampaignSelectNextMission { .. }
            | CampaignSwapPendingToAccessibleMissions
            | CampaignHarvestProductionSectorState
            | CampaignSellProductionItem { .. }
            | CampaignConvertSelectedPeasantsToBlazons
            | ApplyQuitMissionUpdates { .. }
            | QuitMissionRequested
            | AcknowledgePseudoMissionDebrief
            | ForceMissionEnd { .. }
            | SetAmountOfSpeaking { .. }
            | SetFixHardReactionTimes { .. }
            | SetUnbindingEnabled { .. }
            | SetSherwoodTrading { .. }
            | SetDiplomacyEnabled { .. }
            | SetNpcFactionWars { .. }
            | SetDiplomacyRelationship { .. }
            | ModalDismiss { .. }
            | ConnectSeat { .. }
            | DisconnectSeat { .. }
            | SetReusableCloaks { .. }
            | SetCleanHandsNpcKillsInvalidate { .. }
            | SetItemGameplayConfig { .. }
            | SetNoiseDistractionFeedback { .. }
            | SetTimedMissionsEnabled { .. }
            | SetDynamicAmbienceEnabled { .. }
            | SetCombatGestureRules { .. }
            | SetFogOfWar { .. }
            | SetExcludeStartingDeadSoldiersFromPreservedLives { .. }
            | SetExcludeRequiredKillsFromPreservedLives { .. }
            | SetKeepMovingInCombat { .. }
            | SetAutoLoot { .. }
            | CampaignPurchasePerk { .. }
            | SetNoFriendlyFireDamage { .. }
            | SetNoFriendlyFireKnockback { .. }
            | SetExtraGuards { .. }
            | SetCoopPause { .. }
            | CampaignPurchaseSkill { .. }
            | AttestMissionAchievementResults { .. }
            | Unhorse { .. }
            | HarnessScriptedWin => true,
        }
    }

    fn validate_recorded_interaction_identities(
        &self,
        actor: EntityId,
        target: EntityId,
    ) -> Result<(), RecordedInteractionIdentityError> {
        if self
            .get_entity(actor)
            .and_then(|entity| entity.pc_data())
            .is_none()
        {
            return Err(RecordedInteractionIdentityError::MissingOrNonPcActor);
        }
        if self.get_entity(target).is_none() {
            return Err(RecordedInteractionIdentityError::MissingTarget);
        }
        Ok(())
    }

    fn apply_command_for_seat_with_replay_context(
        &mut self,
        tcx: TickCtx<'_>,
        display: &mut CameraDisplayState,
        seat: usize,
        cmd: &PlayerCommand,
        recorded_nested_selection_action: bool,
    ) {
        use PlayerCommand::*;

        if !self.coop_command_authorized(seat, cmd) {
            tracing::warn!(seat, ?cmd, "co-op ownership rejected command");
            return;
        }
        self.cancel_quick_action_feats_for_manual_order(cmd);
        if !self.command_passes_preflight(seat, cmd) {
            return;
        }

        // Append-while-recording hook.  Records one `QuickActionStep`
        // per sim-affecting player command addressed at the currently
        // recording PC, keyed by the resolved Action (portrait bar)
        // so the macro-icon strip can render per-step titbit frames.
        self.record_macro_step_for(seat, cmd, tcx.assets);
        // Keep routing exhaustive here. Family helpers only handle admitted
        // commands, and there is deliberately no shared epilogue: a family's
        // early return must finish this command without any later mutation.
        match cmd {
            Noop => {} // consumed input, no action
            ScriptKeyPressed { virtual_key } => {
                self.apply_script_key_pressed_command(tcx, *virtual_key)
            }

            // ── Movement ────────────────────────────────────────
            GroupMove { .. } => self.apply_group_move_command(tcx, cmd),
            DirectMove {
                actors,
                direction,
                running,
            } => {
                for &owner in actors {
                    self.apply_direct_move(tcx, owner, *direction, *running);
                }
            }
            // Stopping an actor leaves its default Wait element alone. For real
            // movement it rewrites/stops the sequence so its transition can
            // finish; it does not directly force the action state to Waiting.
            StopPc { pc_id } => self.stop_actor_orders(
                tcx,
                &mut Vec::new(),
                *pc_id,
                crate::sequence::SequencePriority::Normal,
            ),
            Unhorse { target } => self.unhorse_soldier(*target),
            // Per-PC gameplay policy, not a player gesture: the perk system
            // (and later the skill tree) sets it, and the value rides the
            // command stream so replays and peers agree.
            SetKeepMovingInCombat { pcs, enabled } => self.set_keep_moving_in_combat(pcs, *enabled),
            SetAutoLoot { pcs, enabled } => self.set_auto_loot(pcs, *enabled),
            SetNoFriendlyFireDamage { pcs, enabled } => {
                self.set_no_friendly_fire_damage(pcs, *enabled)
            }
            SetNoFriendlyFireKnockback { pcs, enabled } => {
                self.set_no_friendly_fire_knockback(pcs, *enabled)
            }
            SetCoopPause {
                paused,
                frame,
                decision_id,
            } => {
                // The authoritative dispatcher above already refuses this
                // command from non-host seats. Keep the defence in depth so a
                // future caller cannot bypass `requires_host_authority`.
                if seat != usize::from(crate::player_command::PlayerId::HOST.0) {
                    tracing::warn!(seat, "ignored non-host cooperative-pause command");
                } else {
                    self.control.set_coop_pause(*paused, *frame, *decision_id);
                }
            }
            CampaignPurchasePerk {
                character_idx,
                perk,
            } => self.campaign_purchase_perk(*character_idx, *perk),
            CampaignPurchaseSkill {
                character_idx,
                node,
            } => self.campaign_purchase_skill(*character_idx, *node),

            // ── Sequence-based interactions ──────────────────────
            LaunchInteraction { .. } => self.apply_launch_interaction_command(tcx, cmd),
            LaunchGroundTarget { .. } => self.apply_launch_ground_target_command(tcx, cmd),
            LaunchSelfAbility { actor, command } => self.dispatch_self_ability(tcx, actor, command),
            LaunchScrollRead { .. } => self.apply_launch_scroll_read_command(tcx, cmd),

            // ── Swordfight ──────────────────────────────────────
            EnterSwordfight { .. } => self.apply_enter_swordfight_command(tcx, cmd),
            SwordStrikeCmd { .. } => self.apply_sword_strike_command(tcx, cmd),
            SetPrincipalOpponent { actor, opponent_id } => {
                self.set_as_new_principal_opponent(tcx, *actor, *opponent_id)
            }

            ClearShootList { pc_id } => {
                self.clear_pc_shoot_list(*pc_id);
            }
            DropAmmo { .. } => self.apply_drop_ammo_command(tcx, cmd),
            DropAleAt { .. } => self.apply_drop_ale_at_command(tcx, cmd),
            ShieldSelectProtected { protected_pc, .. } => {
                self.apply_shield_select_protected_command(*protected_pc)
            }
            RaiseShieldWithDanger { .. } => self.apply_raise_shield_with_danger_command(tcx, cmd),

            // ── Posture ─────────────────────────────────────────
            CrouchDown => self.apply_crouch_down(tcx, seat),
            StandUp => self.apply_stand_up(tcx, seat),

            // ── Action bar / selection / modifier keys ──────────
            SelectAction { .. }
            | SelectResolvedAction { .. }
            | SelectPlannedAction { .. }
            | SelectPlannedShieldProtected { .. }
            | CancelPlannedAction
            | CancelAction { .. }
            | UnselectAllActions
            | MouseRightDown
            | MouseRightUp
            | SetLockAlt(..)
            | KeyControl
            | KeyReleaseControl
            | SelectPc { .. }
            | TogglePcSelection { .. }
            | UnselectPc { .. }
            | BoxSelect { .. }
            | BoxUnselect { .. }
            | SelectAllPcs
            | UnselectAllPcs
            | AssignQuickGroup { .. }
            | RecallQuickGroup { .. }
            | SelectByPortrait { .. }
            | SelectTacticalUnits { .. }
            | BoxSelectTacticalUnits { .. }
            | ClearTacticalSelection
            | PinTacticalSelection
            | UnpinTacticalGroup { .. }
            | SelectTacticalGroup { .. }
            | PageTacticalPortraits { .. } => {
                self.dispatch_selection_input_command(
                    tcx,
                    seat,
                    cmd,
                    recorded_nested_selection_action,
                );
            }

            MoveTacticalUnits { .. } => self.apply_move_tactical_units_command(tcx, seat, cmd),
            SetCombatStance { soldiers, stance } => {
                self.set_tactical_stance(tcx, soldiers, *stance)
            }
            SetTacticalFormation { .. } => self.apply_set_tactical_formation_command(cmd),
            SetTacticalPatrol { .. } => self.apply_set_tactical_patrol_command(tcx, cmd),
            SetTacticalFollow { .. } => self.apply_set_tactical_follow_command(tcx, cmd),
            ReleaseTacticalControl => self.release_tactical_control(tcx),

            // ── Special ─────────────────────────────────────────
            ResetComa { pc_id } => self.reset_coma(tcx, *pc_id),
            SendReinforcement { pc_id } => self.request_reinforcement(*pc_id),
            // Use actor-level fast-movement conversion so the pathfinder + queued
            // transitions get rewritten, not just the element-level
            // action.
            MakePcFast { pc_id } => self.actor_make_fast(tcx.sim, *pc_id),
            BeggarDontTalkStamp { beggar_id } => self.stamp_beggar_dont_talk_counter(*beggar_id),
            MakePcSlow { pc_id } => self.actor_make_slow(tcx.sim, *pc_id),
            MakePcUpright { pc_id } => self.actor_make_upright(tcx, *pc_id),
            MakePcCrouched { pc_id } => self.actor_make_crouched(tcx, *pc_id),

            ChangeState(req) => {
                self.change_state(display, seat, *req);
            }

            // ── Speed / pacing ──────────────────────────────────
            SetFastForward => self.set_fast_forward(),

            // ── QA macro recording ─────────────────────────────
            StopRecordingMacro
            | StartMacro { .. }
            | DeleteMacro { .. }
            | StartRecordingMacro { .. }
            | ChangeQaMemory { .. }
            | QueueQuickAction { .. }
            | MakeQueuedActionFast { .. } => {
                self.dispatch_quick_action_command(tcx, display, seat, cmd);
            }

            // ── Per-frame aim orientation ──────────────────────
            PerformOrientation { mouse_map } => self.perform_orientation(tcx, *mouse_map),
            PerformResolvedOrientation { .. } => {
                self.apply_perform_resolved_orientation_command(tcx, seat, cmd)
            }

            // ── Cheats ──────────────────────────────────────────
            SetGoldenEyeMode { on } => self.set_golden_eye_mode(*on),

            // ── Host-driven sim mutations routed through commands ─
            SetMenToBlazonConversionMode { on } => self.set_men_to_blazon_conversion_mode(*on),
            RegisterPeasantName { name } => self.register_peasant_name(name.clone()),
            DispatchStartupMessage { msg, arg1, arg2 } => {
                self.dispatch_startup_message(tcx, *msg, *arg1, *arg2)
            }
            RevealAllBlips => self.reveal_all_blips(),
            CampaignSelectNextMission { mission_idx } => {
                // A switch that would strand a pending practice return is a
                // named refusal, not a host-authority panic: log the reason and
                // leave campaign state untouched.
                if let Err(error) = self
                    .mission_domain
                    .campaign
                    .select_next_mission(*mission_idx, &tcx.assets.profile_manager)
                {
                    tracing::warn!(seat, %error, "refused mission selection");
                }
            }
            CampaignSwapPendingToAccessibleMissions => self
                .mission_domain
                .campaign
                .swap_pending_to_accessible_missions(),
            CampaignHarvestProductionSectorState => {
                self.harvest_production_sector_state(tcx.assets)
            }
            CampaignSellProductionItem { .. } => {
                self.apply_campaign_sell_production_item_command(tcx.assets, seat, cmd)
            }
            CampaignConvertSelectedPeasantsToBlazons => {
                self.convert_selected_peasants_to_blazons(tcx.sim, &tcx.assets.profile_manager)
            }
            ApplyQuitMissionUpdates { .. } => self.apply_quit_mission_updates_command(tcx, cmd),
            AttestMissionAchievementResults {
                key,
                policy,
                context,
            } => self.apply_mission_achievement_attestation(
                *key,
                *policy,
                *context,
                &tcx.assets.profile_manager,
            ),
            QuitMissionRequested => self.apply_quit_mission_requested_command(),
            AcknowledgePseudoMissionDebrief => self
                .mission_domain
                .campaign
                .reset_last_pseudo_mission_status(),
            ForceMissionEnd { .. } if seat != PlayerId::HOST.0 as usize => {
                // The session authority ends a mission. A client that latched
                // one locally would end a mission its host is still running.
                tracing::warn!(seat, "refused a mission-end trigger from a non-host seat");
            }
            ForceMissionEnd { result } if *result == crate::game_operation::MissionResult::Won => {
                // WIN is a normal win, not an instant ending. Mark it the way
                // the script's `win(true)` does: the 235 "leave now" prompt
                // fires next frame, and accepting it finishes the mission.
                // Declining leaves `mission_won` set, which keeps the rail's
                // finish badge available until the player changes their mind.
                if !self.mission_domain.state.quit_won
                    && !self.mission_domain.state.quit_lost
                    && !self.mission_domain.state.quit_interrupted
                {
                    self.win(true);
                }
            }
            ForceMissionEnd { result } => {
                // One attempt has one outcome: a second trigger after the flags
                // were latched is the same decision arriving twice, not a new
                // ending, so the refusal is a debug note rather than an error.
                if let Err(reason) = self.end_mission(*result) {
                    tracing::debug!(%reason, "mission-end trigger was already satisfied");
                }
            }
            HarnessScriptedWin if seat != PlayerId::HOST.0 as usize => {
                // The session authority marks a scripted victory. A client that
                // latched one locally would win a mission its host is still
                // running, and the next host snapshot would contradict it.
                tracing::warn!(seat, "refused a scripted-win trigger from a non-host seat");
            }
            HarnessScriptedWin => {
                // The replicated scripted-victory path: mark the win exactly as
                // the script's own `win(true)` does, so the 235 "leave now"
                // prompt fires next frame and accepting it finishes the mission.
                // The marker is emitted on every seat that applies the command,
                // so the harness log proves both seats reached the scripted win.
                if !self.mission_domain.state.quit_won
                    && !self.mission_domain.state.quit_lost
                    && !self.mission_domain.state.quit_interrupted
                {
                    tracing::info!(target: "rh_harness", "harness native victory path: HarnessMarkMissionWon yielded the scripted Win command");
                    self.win(true);
                }
            }
            TeleportSelectedToPoint { .. } => {
                self.apply_teleport_selected_to_point_command(tcx, cmd)
            }

            // ── Minimap ─────────────────────────────────────────
            MinimapResize { .. }
            | MinimapMouseDown { .. }
            | MinimapMouseMove { .. }
            | MinimapMouseUp { .. }
            | CenterCameraOnPoint { .. }
            | MinimapRightClick
            | MinimapToggle
            | SelectFollowElement { .. }
            | SetAmountOfSpeaking { .. }
            | SetFixHardReactionTimes { .. }
            | SetFogOfWar { .. }
            | SetTimedMissionsEnabled { .. }
            | SetDynamicAmbienceEnabled { .. }
            | SetCombatGestureRules { .. }
            | SetUnbindingEnabled { .. }
            | SetCleanHandsNpcKillsInvalidate { .. }
            | SetExcludeStartingDeadSoldiersFromPreservedLives { .. }
            | SetExcludeRequiredKillsFromPreservedLives { .. }
            | SetReusableCloaks { .. }
            | SetItemGameplayConfig { .. }
            | SetNoiseDistractionFeedback { .. }
            | SetSherwoodTrading { .. }
            | SetDiplomacyEnabled { .. }
            | SetNpcFactionWars { .. }
            | SetDiplomacyRelationship { .. }
            | SetExtraGuards { .. } => {
                self.dispatch_camera_control_command(tcx, seat, cmd);
            }

            HeroSpeak { pc_id, expression } => self.hero_speaking(tcx.assets, *pc_id, *expression),

            // Double-click centring re-seeds the native selection fade so the
            // outline shows again once the camera has moved. This is a pure
            // presentation follow-up; it does not change selection or replay
            // state beyond the (deterministic) hulk animation counters.
            ReseedSelectionHulk { pc_id } => self.apply_select_hulk(*pc_id, 1.0),

            // Host-side record of a drained modal. The actual
            // dismissal happens in the game session loop; the engine
            // has no state to mutate for this variant — carrying it in
            // the command stream is what lets replays auto-dismiss.
            ModalDismiss { .. } => {}

            // ── Seat lifecycle ──────────────────────────────────
            // The target seat is in the command payload, NOT the
            // dispatch `seat` parameter — the host can issue these
            // on behalf of a peer that hasn't materialised yet.
            ConnectSeat {
                player_id: target,
                nickname,
            } => self.dispatch_connect_seat(target, nickname),
            DisconnectSeat { player_id: target } => self.dispatch_disconnect_seat(target),
        }
    }

    /// Applies one already-admitted command from the selection input family.
    /// The exhaustive outer dispatcher selects this family after macro recording.
    fn dispatch_selection_input_command(
        &mut self,
        tcx: TickCtx<'_>,
        seat: usize,
        cmd: &PlayerCommand,
        recorded_nested_selection_action: bool,
    ) {
        use PlayerCommand::*;
        match cmd {
            SelectAction {
                pc_id,
                action_index,
            } => {
                self.select_pc_action_by_index_from_message(tcx, seat, *pc_id, *action_index as u8);
            }
            SelectResolvedAction { pc_id, action } => {
                self.set_pc_action_from_message(tcx, seat, *pc_id, *action);
            }
            SelectPlannedAction { pc_id, action } => {
                if !self.players.seats[seat].selection.contains(pc_id) {
                    tracing::warn!(?pc_id, ?action, "ignored planned action for unselected PC");
                    return;
                }
                self.players.seats[seat].planned_action =
                    if self.players.seats[seat].planned_action == *action {
                        crate::profiles::Action::NoAction
                    } else {
                        *action
                    };
                self.players.seats[seat].planned_shield_target = None;
            }
            SelectPlannedShieldProtected {
                actor,
                protected_pc,
            } => {
                let planned = self.players.seats[seat].planned_action;
                if !self.players.seats[seat].selection.contains(actor)
                    || !matches!(
                        planned,
                        crate::profiles::Action::Shield | crate::profiles::Action::BigShield
                    )
                {
                    tracing::warn!(
                        ?actor,
                        ?protected_pc,
                        ?planned,
                        "ignored invalid planned shield protectee"
                    );
                    return;
                }
                let valid = self
                    .get_entity(*protected_pc)
                    .and_then(crate::element::Entity::pc_data)
                    .is_some_and(|pc| pc.life_points > 0);
                if !valid {
                    tracing::warn!(
                        ?protected_pc,
                        "ignored unavailable planned shield protectee"
                    );
                    return;
                }
                self.players.seats[seat].planned_shield_target = Some((*actor, *protected_pc));
            }
            CancelPlannedAction => {
                self.players.seats[seat].planned_action = crate::profiles::Action::NoAction;
                self.players.seats[seat].planned_shield_target = None;
            }
            CancelAction { pc_id } => {
                self.set_pc_action_from_message(
                    tcx,
                    seat,
                    *pc_id,
                    crate::profiles::Action::NoAction,
                );
            }
            UnselectAllActions => {
                for pc_id in self.players.seats[seat].selection.clone() {
                    self.unselect_action(tcx, pc_id);
                }
                self.players.seats[seat].selected_action = crate::profiles::Action::NoAction;
            }
            MouseRightDown => {
                self.feedback
                    .pending_side_effects
                    .host_events
                    .push(super::HostEvent::SetRightMouseDown { down: true });
            }
            MouseRightUp => {
                self.feedback
                    .pending_side_effects
                    .host_events
                    .push(super::HostEvent::SetRightMouseDown { down: false });
            }
            SelectPc { pc_id, append } => {
                self.dispatch_pc_selection(
                    tcx,
                    seat,
                    pc_id,
                    append,
                    recorded_nested_selection_action,
                );
            }
            TogglePcSelection { pc_id } => {
                self.toggle_pc_selection(tcx, seat, *pc_id);
                self.update_recording_after_selection_change();
            }
            UnselectPc { pc_id } => {
                if self.players.seats[seat].selection.contains(pc_id) {
                    self.unselect_single_pc(*pc_id);
                    self.update_recording_after_selection_change();
                    self.emit_character_selection_followups();
                }
            }
            BoxSelect { pt1, pt2, shift } => {
                self.apply_box_select(tcx, seat, *pt1, *pt2, *shift);
                self.update_recording_after_selection_change();
            }
            BoxUnselect { pt1, pt2 } => {
                self.apply_box_unselect(seat, *pt1, *pt2);
                self.update_recording_after_selection_change();
            }
            SelectAllPcs => {
                self.select_all_pcs(tcx, seat);
                self.update_recording_after_selection_change();
            }
            UnselectAllPcs => {
                self.unselect_all_pcs(seat);
                self.update_recording_after_selection_change();
            }
            AssignQuickGroup { index } => {
                self.assign_quick_group(seat, *index as usize);
            }
            RecallQuickGroup { index } => {
                self.recall_quick_group(tcx.assets, seat, *index as usize);
                self.update_recording_after_selection_change();
            }
            SelectByPortrait {
                portrait_index,
                append,
            } => {
                self.dispatch_portrait_selection(tcx, seat, portrait_index, append);
            }
            SelectTacticalUnits { soldiers, append } => {
                self.select_tactical_units(seat, soldiers, *append);
            }
            BoxSelectTacticalUnits { pt1, pt2, shift } => {
                self.box_select_tactical_units(seat, *pt1, *pt2, *shift);
            }
            ClearTacticalSelection => {
                self.players.tactical.ensure_seat(seat).selection.clear();
            }
            PinTacticalSelection => self.pin_tactical_selection(seat),
            UnpinTacticalGroup { group_id } => self.unpin_tactical_group(seat, *group_id),
            SelectTacticalGroup { group_id, append } => {
                if !append {
                    self.unselect_all_pcs(seat);
                }
                self.select_tactical_group(seat, *group_id, *append);
            }
            PageTacticalPortraits { delta } => self.page_tactical_portraits(seat, *delta),
            SetLockAlt(on) => {
                self.players.seats[seat].is_lock_alt = *on;
            }
            KeyControl => {
                self.players.seats[seat].action_before_control =
                    self.players.seats[seat].selected_action;
                self.save_action_for_selected_pcs(seat);
                // Park every selected PC at NoAction so the held ctrl
                // key lets the follow-up move command run unobstructed.
                // The per-PC `current_action` write + `unselect_action`
                // loop matches the body of `set_pc_action` for the
                // NoAction path, skipping the rubber-band /
                // `ignore_next_drag` side-effects (those belong to the
                // action-pick flow, not a modifier key).
                for id in self.players.seats[seat].selection.clone() {
                    let cur = self
                        .get_entity(id)
                        .and_then(|e| e.pc_data())
                        .map(|pc| pc.current_action)
                        .unwrap_or(crate::profiles::Action::NoAction);
                    if cur != crate::profiles::Action::NoAction {
                        self.unselect_action(tcx, id);
                    }
                    if let Some(entity) = self.get_entity_mut(id)
                        && let Some(pc) = entity.pc_data_mut()
                    {
                        pc.current_action = crate::profiles::Action::NoAction;
                    }
                }
                self.feedback
                    .pending_side_effects
                    .request_signal(crate::engine::HostSignal::InvalidateTrajectoryPreview);
                self.players.seats[seat].selected_action = crate::profiles::Action::NoAction;
            }
            #[cfg(not(target_os = "macos"))]
            KeyReleaseControl => {
                // Original restores the messenger-global action captured on
                // Ctrl press, then fans that one action over the selection.
                let restore = self.players.seats[seat].action_before_control;
                let ids = self.players.seats[seat].selection.clone();
                for id in ids {
                    let cur = match self.get_entity(id).and_then(|e| e.pc_data()) {
                        Some(pc) => pc.current_action,
                        None => continue,
                    };
                    if cur != restore {
                        self.unselect_action(tcx, id);
                    }
                    if let Some(entity) = self.get_entity_mut(id)
                        && let Some(pc) = entity.pc_data_mut()
                    {
                        pc.current_action = restore;
                    }
                }
                self.players.seats[seat].selected_action = restore;
                self.feedback
                    .pending_side_effects
                    .request_signal(crate::engine::HostSignal::InvalidateTrajectoryPreview);
            }
            #[cfg(target_os = "macos")]
            KeyReleaseControl => {
                // macOS uses ctrl as stop-action, so releasing ctrl
                // does NOT restore the pre-ctrl action.  No-op.
            }

            _ => {
                unreachable!("command routed to the wrong dispatch_selection_input_command family")
            }
        }
    }

    /// Applies one already-admitted command from the quick action family.
    /// The exhaustive outer dispatcher selects this family after macro recording.
    fn dispatch_quick_action_command(
        &mut self,
        tcx: TickCtx<'_>,
        display: &mut CameraDisplayState,
        seat: usize,
        cmd: &PlayerCommand,
    ) {
        use PlayerCommand::*;
        match cmd {
            StopRecordingMacro => {
                self.stop_recording_macro();
            }
            StartMacro { pc, slot } => {
                if pc.is_none()
                    && self.control.sim_config.coop.control != crate::coop::CharacterControl::Shared
                {
                    let allowed: Vec<_> = self
                        .world
                        .pc_ids
                        .iter()
                        .copied()
                        .filter(|&id| self.coop_can_select(seat, id))
                        .collect();
                    for id in allowed {
                        self.apply_start_macro(tcx, display, Some(id), *slot);
                    }
                } else {
                    self.apply_start_macro(tcx, display, *pc, *slot);
                }
            }
            DeleteMacro { pc, slot } => {
                if pc.is_none()
                    && self.control.sim_config.coop.control != crate::coop::CharacterControl::Shared
                {
                    let allowed: Vec<_> = self
                        .world
                        .pc_ids
                        .iter()
                        .copied()
                        .filter(|&id| self.coop_can_select(seat, id))
                        .collect();
                    for id in allowed {
                        self.apply_delete_macro(display, Some(id), *slot);
                    }
                } else {
                    self.apply_delete_macro(display, *pc, *slot);
                }
            }
            StartRecordingMacro { pc, slot } => {
                self.apply_start_recording_macro(seat, *pc, *slot);
            }
            ChangeQaMemory { slot } => {
                self.apply_change_qa_memory(seat, *slot);
            }
            QueueQuickAction { action, command } => {
                let command = command.to_player_command();
                self.apply_queue_quick_action(tcx, display, seat, *action, &command);
            }
            MakeQueuedActionFast { pc_id } => {
                self.apply_make_queued_action_fast(tcx.sim, *pc_id);
            }
            _ => unreachable!("command routed to the wrong dispatch_quick_action_command family"),
        }
    }

    /// Applies one already-admitted command from the camera control family.
    /// The exhaustive outer dispatcher selects this family after macro recording.
    fn dispatch_camera_control_command(
        &mut self,
        tcx: TickCtx<'_>,
        seat: usize,
        cmd: &PlayerCommand,
    ) {
        use PlayerCommand::*;
        match cmd {
            MinimapResize { base, corner_size } => {
                let screen = Self::director_camera_view_size();
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::Resize {
                            base: *base,
                            corner_size: *corner_size,
                            screen_width: screen.x,
                            screen_height: screen.y,
                        },
                    },
                );
            }
            MinimapMouseDown {
                click_pt,
                continuing_drag,
            } => {
                let screen = Self::director_camera_view_size();
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::MouseDown {
                            click_pt: *click_pt,
                            screen_width: screen.x,
                            screen_height: screen.y,
                        },
                    },
                );
                // The host resolves this before dispatch. Do not infer an
                // engine message from rollback-local minimap scratch.
                if *continuing_drag {
                    self.feedback.pending_side_effects.host_events.push(
                        super::HostEvent::ClearPlayerInputFocus {
                            player_id: crate::player_command::PlayerId(seat as u8),
                        },
                    );
                }
            }
            MinimapMouseMove {
                mouse_pt,
                left_mouse_down,
                continuing_drag,
            } => {
                let screen = Self::director_camera_view_size();
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::MouseMove {
                            mouse_pt: *mouse_pt,
                            left_mouse_down: *left_mouse_down,
                            screen_width: screen.x,
                            screen_height: screen.y,
                        },
                    },
                );
                if *continuing_drag {
                    // Continuing-drag focus is command-derived. The host
                    // presentation mutation above may legitimately differ
                    // on a rollback scratch display.
                    self.feedback.pending_side_effects.host_events.push(
                        super::HostEvent::ClearPlayerInputFocus {
                            player_id: crate::player_command::PlayerId(seat as u8),
                        },
                    );
                }
            }
            MinimapMouseUp { on_minimap } => {
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::MouseUp {
                            on_minimap: *on_minimap,
                        },
                    },
                );
            }
            CenterCameraOnPoint { point } => {
                let level_size = self.feedback.cutscene_camera.level_size;
                assert!(
                    point.x.is_finite()
                        && point.y.is_finite()
                        && point.x >= 0.0
                        && point.y >= 0.0
                        && point.x <= level_size.x
                        && point.y <= level_size.y,
                    "camera center point ({}, {}) is outside required level bounds ({}, {})",
                    point.x,
                    point.y,
                    level_size.x,
                    level_size.y
                );
                if self.is_zoom_possible() {
                    self.players.seats[seat].locker_active = false;
                    self.center_on_point(seat, *point);
                }
            }
            MinimapRightClick => {
                // Unconditional close animation start (no
                // transition_counter guard) so a right-click during the
                // opening animation immediately reverses to closing.
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::RightClick,
                    },
                );
            }
            MinimapToggle => {
                // Open if hidden, close if shown.  Both arms set the
                // counters unconditionally so an in-flight transition
                // reverses immediately, and the close arm also flips
                // the UI state to Selected.
                self.feedback.pending_side_effects.host_events.push(
                    super::HostEvent::PlayerMinimap {
                        player_id: crate::player_command::PlayerId(seat as u8),
                        event: super::MinimapHostEvent::Toggle,
                    },
                );
            }

            // ── Display / UI setters ────────────────────────────
            SelectFollowElement { entity_id } => {
                self.select_follow_element(seat, *entity_id);
            }
            SetAmountOfSpeaking { amount } => {
                assert!(
                    *amount <= 9,
                    "SetAmountOfSpeaking requires the sound-menu range 0..=9, got {amount}"
                );
                self.control.sim_config.amount_of_speaking = *amount;
            }
            SetFixHardReactionTimes { enabled } => {
                self.control.sim_config.fix_hard_reaction_times = *enabled;
            }
            SetFogOfWar { enabled } => {
                if seat != usize::from(PlayerId::HOST.0) {
                    tracing::warn!(seat, "ignored non-host fog-of-war setting command");
                } else if self.control.rng.original_replay_cursor().is_some() && *enabled {
                    tracing::warn!("Original parity playback cannot enable fog of war");
                    self.control.sim_config.fog_of_war = false;
                } else {
                    self.control.sim_config.fog_of_war = *enabled;
                    if *enabled {
                        // Settings commands are applied after the ordinary frame
                        // tick. Populate current sight immediately so enabling
                        // fog cannot present one black or stale frame while
                        // waiting for the next periodic scan.
                        self.refresh_fog_of_war(tcx.assets, true);
                    }
                }
            }
            SetTimedMissionsEnabled { enabled } => {
                if seat == usize::from(crate::player_command::PlayerId::HOST.0) {
                    self.control.sim_config.enable_timed_missions = *enabled;
                } else {
                    tracing::warn!(seat, "ignored non-host timed-mission setting command");
                }
            }
            SetDynamicAmbienceEnabled { enabled } => {
                if seat == usize::from(crate::player_command::PlayerId::HOST.0) {
                    self.control.sim_config.enable_dynamic_ambience = *enabled;
                } else {
                    tracing::warn!(seat, "ignored non-host ambience setting command");
                }
            }
            SetCombatGestureRules {
                more_combat_gestures,
                gesture_quality_damage,
            } => {
                if seat == usize::from(PlayerId::HOST.0) {
                    self.control.sim_config.more_combat_gestures = *more_combat_gestures;
                    self.control.sim_config.gesture_quality_damage = *gesture_quality_damage;
                } else {
                    tracing::warn!(seat, "ignored non-host combat-gesture setting command");
                }
            }
            SetUnbindingEnabled { enabled } => {
                self.control.sim_config.enable_unbinding = *enabled;
            }
            SetCleanHandsNpcKillsInvalidate { enabled } => {
                self.control.sim_config.clean_hands_npc_kills_invalidate = *enabled;
                self.mission_domain
                    .achievements
                    .refresh_clean_hands_rule(*enabled)
                    .expect("achievement results changed after mission finalization");
            }
            SetExcludeStartingDeadSoldiersFromPreservedLives { enabled } => {
                self.control
                    .sim_config
                    .exclude_starting_dead_soldiers_from_preserved_lives = *enabled;
            }
            SetExcludeRequiredKillsFromPreservedLives { enabled } => {
                self.control
                    .sim_config
                    .exclude_required_kills_from_preserved_lives = *enabled;
            }
            SetReusableCloaks { enabled } => {
                self.set_reusable_cloaks_enabled(tcx, *enabled);
            }
            SetItemGameplayConfig { config } => {
                if self.control.rng.original_replay_cursor().is_some() {
                    tracing::warn!("ignoring item-rebalance command during Original-parity replay");
                    self.control.sim_config.item_gameplay =
                        crate::gameplay_config::ItemGameplayConfig::classic();
                } else {
                    self.control.sim_config.item_gameplay = *config;
                }
            }
            SetNoiseDistractionFeedback { enabled } => {
                if self.control.rng.original_replay_cursor().is_some() {
                    tracing::warn!("ignoring stone-feedback command during Original-parity replay");
                    self.control.sim_config.noise_distraction_feedback = false;
                } else {
                    self.control.sim_config.noise_distraction_feedback = *enabled;
                }
            }
            SetSherwoodTrading { enabled } => {
                if seat == usize::from(PlayerId::HOST.0) {
                    self.control.sim_config.sherwood_trading = *enabled;
                } else {
                    tracing::warn!(seat, "non-host Sherwood trading setting command rejected");
                }
            }
            SetDiplomacyEnabled { enabled } => {
                self.control.sim_config.diplomacy = *enabled;
                self.mission_domain.diplomacy.set_enabled(*enabled);
                self.reconcile_diplomacy_runtime();
                self.refresh_fog_of_war(tcx.assets, true);
            }
            SetNpcFactionWars { enabled } => {
                self.control.sim_config.npc_faction_wars = *enabled;
                self.mission_domain.diplomacy.set_npc_faction_wars(*enabled);
                self.reconcile_diplomacy_runtime();
                self.refresh_fog_of_war(tcx.assets, true);
            }
            SetDiplomacyRelationship {
                first,
                second,
                relationship,
            } => {
                self.mission_domain
                    .diplomacy
                    .set_relationship_ids(*first, *second, *relationship)
                    .unwrap_or_else(|error| panic!("invalid diplomacy command: {error}"));
                self.reconcile_diplomacy_runtime();
                self.refresh_fog_of_war(tcx.assets, true);
            }
            SetExtraGuards { enabled } => {
                if seat != usize::from(PlayerId::HOST.0) {
                    tracing::warn!(seat, "ignored non-host extra-guards setting command");
                } else if self.control.rng.original_replay_cursor().is_some() && *enabled {
                    tracing::warn!("Original parity playback cannot enable extra guards");
                    self.control.sim_config.extra_guards = false;
                } else {
                    self.control.sim_config.extra_guards = *enabled;
                }
            }
            _ => unreachable!("command routed to the wrong dispatch_camera_control_command family"),
        }
    }

    fn apply_command_authoritative(
        &mut self,
        tcx: TickCtx<'_>,
        camera: &mut CameraDisplayState,
        seat: usize,
        command: &PlayerCommand,
    ) {
        self.apply_command_for_seat_with_replay_context(tcx, camera, seat, command, false);
    }
}

/// Admission steps and per-arm handlers of
/// `apply_command_for_seat_with_replay_context`. Arm handlers receive the
/// whole command so the dispatcher stays a flat table; each destructures its
/// own variant and is only reachable from the matching arm.
impl EngineInner {
    /// A new manual order cannot inherit an earlier quick-action feat.
    fn cancel_quick_action_feats_for_manual_order(&mut self, cmd: &PlayerCommand) {
        use PlayerCommand::*;
        match cmd {
            LaunchInteraction { actor, .. }
            | LaunchGroundTarget { actor, .. }
            | LaunchSelfAbility { actor, .. }
            | LaunchScrollRead { actor, .. }
            | EnterSwordfight { actor, .. }
            | SwordStrikeCmd { actor, .. } => {
                self.mission_domain
                    .achievements
                    .cancel_quick_action_for_manual_order(*actor);
            }
            StopPc { pc_id } => {
                self.mission_domain
                    .achievements
                    .cancel_quick_action_for_manual_order(*pc_id);
            }
            GroupMove { actors, .. } | DirectMove { actors, .. } => {
                for actor in actors {
                    self.mission_domain
                        .achievements
                        .cancel_quick_action_for_manual_order(*actor);
                }
            }
            _ => {}
        }
    }

    /// Pre-macro-recording admission gates, in order. Returns `false` when
    /// the command must be dropped without recording or dispatch.
    fn command_passes_preflight(&mut self, seat: usize, cmd: &PlayerCommand) -> bool {
        use PlayerCommand::*;

        // Pre-flight reachability gate for object Take clicks. Bail
        // early when no authorized position can be found from the movement box,
        // target position, and target layer—silently skipping *both* the macro-side
        // sequence registration and the live launch. We gate here,
        // before `record_macro_step_for` (which would otherwise append a
        // `QuickActionStep`) and before the `LaunchInteraction` arm
        // (which installs the QA titbit and kicks off
        // `apply_interaction_with_seek`).
        if let LaunchInteraction {
            actor,
            target,
            command: Command::Take,
            ..
        } = cmd
            && self.is_object_take_target(*target)
            && !self.object_take_reachable(*actor, *target)
        {
            return false;
        }

        // A recorded interaction is about to mutate the actor's QA slot in
        // `record_macro_step_for`. Original already holds concrete actor and
        // antagonist pointers at this boundary; missing replay identities are
        // therefore invalid state, not a NoAction/default-position command.
        if let LaunchInteraction { actor, target, .. } = cmd
            && self.players.qa_recording_for.contains(actor)
        {
            match self.validate_recorded_interaction_identities(*actor, *target) {
                Ok(()) => {}
                Err(RecordedInteractionIdentityError::MissingOrNonPcActor) => {
                    panic!("recorded interaction owner {actor:?} is missing or is not a PC")
                }
                Err(RecordedInteractionIdentityError::MissingTarget) => {
                    panic!("recorded interaction target {target:?} is missing")
                }
            }
        }

        // The original game resolves and authorizes the complete ale-seeking movement before
        // deciding whether to store it as a QA. A forbidden sector or failed
        // move-box authorization therefore stores nothing and leaves macro
        // recording armed; do not let the shared hook append a fake step or
        // the dispatch arm send STOP_RECORDING_MACRO in that case.
        if let DropAleAt {
            actor,
            target_pos,
            already_authorized,
            goal_override,
            goal_sector_index_override,
            ..
        } = cmd
            && self.players.qa_recording_for.contains(actor)
            && self
                .resolve_drop_ale_target(
                    *actor,
                    *target_pos,
                    *already_authorized,
                    *goal_override,
                    *goal_sector_index_override,
                )
                .is_none()
        {
            return false;
        }

        if let Err(error) = cmd.validate_sword_gesture(
            self.control.sim_config.more_combat_gestures,
            self.control.sim_config.gesture_quality_damage,
        ) {
            tracing::warn!(seat, %error, "rejecting invalid sword-gesture command");
            return false;
        }
        true
    }

    fn apply_script_key_pressed_command(&mut self, tcx: TickCtx<'_>, virtual_key: i32) {
        self.call_script_vm(
            tcx,
            crate::engine::ScriptVmKey::Global,
            "KeyPressed",
            &[virtual_key],
            crate::natives::ScriptCallFrame::default(),
        )
        .unwrap_or_else(|error| panic!("Script KeyPressed failed: {error}"));
    }

    fn apply_group_move_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::GroupMove {
            actors,
            destination,
            running,
            show_marker,
            goal_override,
            goal_sector_index_override,
            door_route_override,
            recorded_gate_routes,
            recorded_failed_gate_routes,
        } = cmd
        else {
            unreachable!("apply_group_move_command called for {cmd:?}")
        };
        self.perform_group_move(
            tcx,
            actors,
            *destination,
            *running,
            *show_marker,
            *goal_override,
            *goal_sector_index_override,
            *door_route_override,
            recorded_gate_routes,
            recorded_failed_gate_routes,
        );
        // Play command-acceptance speech for the PC
        // that just accepted the move — the "yes, milord" bark.
        // It lives outside `perform_group_move` because the engine
        // helper has no access to `LevelAssets`; this is the
        // command-dispatch entry point where the assets are in
        // scope.
        for &pc_id in actors {
            if self.players.qa_recording_for.contains(&pc_id) {
                continue;
            }
            if group_move_actor_accepts_command(pc_id, recorded_failed_gate_routes) {
                self.hero_speaking(tcx.assets, pc_id, crate::engine::melee::HERO_ACCEPT_COMMAND);
            }
        }
    }

    fn apply_launch_interaction_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::LaunchInteraction {
            actor,
            target,
            command,
            running,
        } = cmd
        else {
            unreachable!("apply_launch_interaction_command called for {cmd:?}")
        };
        self.dispatch_target_interaction(tcx, actor, target, command, running);
    }

    fn apply_launch_ground_target_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::LaunchGroundTarget {
            actor,
            target_pos,
            command,
            target_field,
            titbit_layer,
        } = cmd
        else {
            unreachable!("apply_launch_ground_target_command called for {cmd:?}")
        };
        self.dispatch_ground_target(tcx, actor, target_pos, command, target_field, titbit_layer);
    }

    fn apply_launch_scroll_read_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::LaunchScrollRead {
            actor,
            target,
            running,
        } = cmd
        else {
            unreachable!("apply_launch_scroll_read_command called for {cmd:?}")
        };
        self.dispatch_scroll_read(tcx, actor, target, running);
    }

    fn apply_enter_swordfight_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::EnterSwordfight {
            actor,
            target,
            running,
        } = cmd
        else {
            unreachable!("apply_enter_swordfight_command called for {cmd:?}")
        };
        self.apply_enter_swordfight(tcx, *actor, *target, *running);
    }

    fn apply_sword_strike_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::SwordStrikeCmd {
            actor,
            target,
            command,
            composite,
            gesture_quality,
            with_seek,
            seek_distance,
        } = cmd
        else {
            unreachable!("apply_sword_strike_command called for {cmd:?}")
        };
        self.dispatch_player_sword_strike(
            tcx,
            actor,
            target,
            command,
            composite,
            gesture_quality,
            with_seek,
            seek_distance,
        );
    }

    fn apply_drop_ammo_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::DropAmmo {
            pc_id,
            action_id,
            amount,
        } = cmd
        else {
            unreachable!("apply_drop_ammo_command called for {cmd:?}")
        };
        self.dispatch_drop_ammo(tcx, pc_id, action_id, amount);
    }

    fn apply_drop_ale_at_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::DropAleAt {
            actor,
            target_pos,
            running,
            already_authorized,
            goal_override,
            goal_sector_index_override,
            recorded_gate_path,
        } = cmd
        else {
            unreachable!("apply_drop_ale_at_command called for {cmd:?}")
        };
        self.dispatch_drop_ale(
            tcx,
            actor,
            target_pos,
            running,
            already_authorized,
            goal_override,
            goal_sector_index_override,
            recorded_gate_path,
        );
    }

    fn apply_shield_select_protected_command(&mut self, protected_pc: EntityId) {
        // Stash the focused PC as the shield protectee and
        // flip `is_protected = false` so the next click resolves
        // the danger point.  No sequence is launched.
        self.world.shield.protected_pc = Some(protected_pc);
        self.world.shield.is_protected = false;
    }

    fn apply_raise_shield_with_danger_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::RaiseShieldWithDanger {
            actor,
            protected_pc,
            danger_point,
            danger_point_layer,
        } = cmd
        else {
            unreachable!("apply_raise_shield_with_danger_command called for {cmd:?}")
        };
        self.dispatch_player_raise_shield(
            tcx,
            actor,
            protected_pc,
            danger_point,
            danger_point_layer,
        );
    }

    fn apply_move_tactical_units_command(
        &mut self,
        tcx: TickCtx<'_>,
        seat: usize,
        cmd: &PlayerCommand,
    ) {
        let PlayerCommand::MoveTacticalUnits {
            soldiers,
            destination,
            running,
            formation,
        } = cmd
        else {
            unreachable!("apply_move_tactical_units_command called for {cmd:?}")
        };
        let leaders = self.players.seats[seat].selection.clone();
        self.command_tactical_move(tcx, soldiers, &leaders, *destination, *running, *formation)
    }

    fn apply_set_tactical_formation_command(&mut self, cmd: &PlayerCommand) {
        let PlayerCommand::SetTacticalFormation {
            soldiers,
            formation,
        } = cmd
        else {
            unreachable!("apply_set_tactical_formation_command called for {cmd:?}")
        };
        self.set_tactical_formation(soldiers, *formation)
    }

    fn apply_set_tactical_patrol_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::SetTacticalPatrol {
            soldiers,
            destination,
            formation,
        } = cmd
        else {
            unreachable!("apply_set_tactical_patrol_command called for {cmd:?}")
        };
        self.set_tactical_patrol(tcx, soldiers, *destination, *formation)
    }

    fn apply_set_tactical_follow_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::SetTacticalFollow {
            soldiers,
            hero,
            formation,
        } = cmd
        else {
            unreachable!("apply_set_tactical_follow_command called for {cmd:?}")
        };
        self.set_tactical_follow(tcx, soldiers, *hero, *formation)
    }

    fn apply_perform_resolved_orientation_command(
        &mut self,
        tcx: TickCtx<'_>,
        seat: usize,
        cmd: &PlayerCommand,
    ) {
        let PlayerCommand::PerformResolvedOrientation {
            pc_id,
            action,
            mouse_map,
            target,
        } = cmd
        else {
            unreachable!("apply_perform_resolved_orientation_command called for {cmd:?}")
        };
        // The Original emits an orientation record only while
        // the messenger action is this action. That global UI
        // state is not otherwise present in every trace frame, so
        // the authoritative replay command must reconstruct it
        // before the pre-update mission script can query
        // HasAnyActionSelected.
        self.players.seats[seat].selected_action = *action;
        self.perform_resolved_orientation(tcx, *pc_id, *action, *mouse_map, *target);
    }

    fn apply_campaign_sell_production_item_command(
        &mut self,
        assets: &LevelAssets,
        seat: usize,
        cmd: &PlayerCommand,
    ) {
        let PlayerCommand::CampaignSellProductionItem {
            request_id,
            prod_type,
            quantity,
        } = cmd
        else {
            unreachable!("apply_campaign_sell_production_item_command called for {cmd:?}")
        };
        self.sell_sherwood_production_item(assets, seat, *request_id, *prod_type, *quantity);
    }

    fn apply_quit_mission_updates_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::ApplyQuitMissionUpdates {
            exit_code,
            difficulty,
            completed_at_unix_seconds,
            campaign_run_nonce,
        } = cmd
        else {
            unreachable!("apply_quit_mission_updates_command called for {cmd:?}")
        };
        self.apply_quit_mission_updates(
            tcx,
            *exit_code,
            *difficulty,
            *completed_at_unix_seconds,
            *campaign_run_nonce,
        );
    }

    fn apply_quit_mission_requested_command(&mut self) {
        // The flag to set depends on whether the mission is
        // already won.  The tick's mission-end arms at
        // `tick.rs:354-368` consume these flags next frame.
        if self.mission_domain.state.mission_won {
            self.mission_domain.state.quit_won = true;
        } else {
            self.mission_domain.state.quit_interrupted = true;
        }
    }

    fn apply_teleport_selected_to_point_command(&mut self, tcx: TickCtx<'_>, cmd: &PlayerCommand) {
        let PlayerCommand::TeleportSelectedToPoint {
            dest,
            layer,
            sector,
            target_frame,
        } = cmd
        else {
            unreachable!("apply_teleport_selected_to_point_command called for {cmd:?}")
        };
        self.manage_input_process_teleport(tcx, *dest, *layer, *sector, *target_frame);
    }

    /// Dismount a live mounted soldier.
    ///
    /// The horse is a presentation/perception property (`SoldierData::rider`);
    /// removing it never touches life points or consciousness. A dead,
    /// unconscious or already-dismounted target is a rejected no-op and is
    /// reported with a warning rather than fabricating a successful unhorse.
    pub(crate) fn unhorse_soldier(&mut self, target: EntityId) {
        let Some(entity) = self.world.entities.get(target) else {
            tracing::warn!(?target, "unhorse target disappeared");
            return;
        };
        let Entity::Soldier(soldier) = entity else {
            tracing::warn!(?target, "unhorse target is not a soldier");
            return;
        };
        if !soldier.soldier.is_mounted() {
            tracing::warn!(?target, "unhorse target has no live mount");
            return;
        }
        if soldier.element.posture().is_dead() || soldier.human.unconscious {
            tracing::warn!(?target, "unhorse target is no longer conscious");
            return;
        }

        if let Some(Entity::Soldier(soldier)) = self.world.entities.get_mut(target) {
            assert!(soldier.soldier.unhorse(), "validated mount vanished");
            soldier.actor.last_executed_rider_charge_order_id = None;
        }
        self.set_entity_posture(target, crate::element::Posture::Upright);
    }

    /// Apply the "fight through, don't stop" perk to a set of PCs.
    ///
    /// The flag lives on `PcData` (serialised, state-hashed) and is read when a
    /// player move order is built: a flagged PC's movement element carries
    /// `MoveFlags::FORCE_SWORD_MOVEMENT`, which is exactly the condition
    /// `abort_orphaned_sword_movement` tests before it retires a sword-animated
    /// move.  Unknown or non-PC ids are ignored rather than panicking: the perk
    /// system addresses PCs by entity id and a stale id must not kill the tick.
    pub(crate) fn set_keep_moving_in_combat(&mut self, pcs: &[EntityId], enabled: bool) {
        for &id in pcs {
            if let Some(pc) = self
                .world
                .entities
                .get_mut(id)
                .and_then(|entity| entity.pc_data_mut())
            {
                pc.keep_moving_in_combat = enabled;
            }
        }
    }

    /// Apply the "loot the knock-out" perk to a set of PCs.
    ///
    /// The flag lives on `PcData` (serialised, state-hashed) and is read by the
    /// knock-out tail when a PC puts a victim down: a flagged looter takes the
    /// money the victim was carrying.  Unknown or non-PC ids are ignored rather
    /// than panicking, for the same reason as `set_keep_moving_in_combat`: a
    /// stale id must not kill the tick.
    pub(crate) fn set_auto_loot(&mut self, pcs: &[EntityId], enabled: bool) {
        for &id in pcs {
            if let Some(pc) = self
                .world
                .entities
                .get_mut(id)
                .and_then(|entity| entity.pc_data_mut())
            {
                pc.auto_loot = enabled;
            }
        }
    }

    /// Apply the "no friendly-fire damage" perk to a set of PCs.
    ///
    /// The flag lives on `PcData` (serialised, state-hashed) and is read where
    /// a PC's strike commits life-point loss: a flagged attacker whose victim
    /// is not hostile by the mission's diplomacy matrix takes no life points
    /// off that victim.  Unknown or non-PC ids are ignored rather than
    /// panicking, for the same reason as `set_keep_moving_in_combat`: a stale
    /// id must not kill the tick.
    pub(crate) fn set_no_friendly_fire_damage(&mut self, pcs: &[EntityId], enabled: bool) {
        for &id in pcs {
            if let Some(pc) = self
                .world
                .entities
                .get_mut(id)
                .and_then(|entity| entity.pc_data_mut())
            {
                pc.no_friendly_fire_damage = enabled;
            }
        }
    }

    /// Apply the "no friendly-fire knockback" perk to a set of PCs.
    ///
    /// The flag lives on `PcData` (serialised, state-hashed) and is read where
    /// a push strike installs its flight: a flagged attacker whose victim is
    /// not hostile by the mission's diplomacy matrix does not displace that
    /// victim.  The hit itself still lands, so the reaction, the sound and the
    /// knock-out path are untouched.  Unknown or non-PC ids are ignored rather
    /// than panicking, for the same reason as `set_keep_moving_in_combat`: a
    /// stale id must not kill the tick.
    pub(crate) fn set_no_friendly_fire_knockback(&mut self, pcs: &[EntityId], enabled: bool) {
        for &id in pcs {
            if let Some(pc) = self
                .world
                .entities
                .get_mut(id)
                .and_then(|entity| entity.pc_data_mut())
            {
                pc.no_friendly_fire_knockback = enabled;
            }
        }
    }

    /// Buy one permanent perk for a campaign character.
    ///
    /// The campaign record owns the purchase: it is paid for in clovers
    /// ([`CampaignValue::Amulets`]) and recorded here, then stamped onto any
    /// live copy of that character so the perk works in the mission where it
    /// was bought.  `character_idx` addresses the campaign character table, not
    /// an entity, because the purchase must also work from a screen with no PC
    /// spawned.
    ///
    /// Affordability is [`perk_purchase_state`], the same rule the panel's row
    /// model uses, so a row the panel offers is exactly a row this accepts.
    ///
    /// Every refusal is logged with the numbers that produced it: the buying
    /// screen asks the same question before issuing the command, so a refusal
    /// here means the two sides disagree and must be visible.
    pub(crate) fn campaign_purchase_perk(&mut self, character_idx: u16, perk: Perk) {
        let campaign = &mut self.mission_domain.campaign;
        let index = usize::from(character_idx);
        let character_count = campaign.characters.len();
        let Some(description) = campaign.characters.get(index) else {
            tracing::warn!(
                character_idx,
                character_count,
                ?perk,
                "perk purchase rejected: campaign has no such character"
            );
            return;
        };
        let owned = description.status.has_perk(perk);
        let cost = perk.cost();
        let clovers = campaign.get_value(CampaignValue::Amulets);
        match perk_purchase_state(perk, clovers, owned) {
            PerkPurchaseState::Affordable => {}
            PerkPurchaseState::Owned => {
                tracing::warn!(
                    character_idx,
                    ?perk,
                    "perk purchase rejected: character already owns it"
                );
                return;
            }
            PerkPurchaseState::Unaffordable => {
                tracing::warn!(
                    character_idx,
                    ?perk,
                    clovers,
                    cost,
                    "perk purchase rejected: clovers do not cover the cost"
                );
                return;
            }
            PerkPurchaseState::WouldSpendLastClover => {
                tracing::warn!(
                    character_idx,
                    ?perk,
                    clovers,
                    cost,
                    minimum_after_purchase = MINIMUM_CLOVERS_AFTER_PURCHASE,
                    "perk purchase rejected: it would spend the last clover"
                );
                return;
            }
        }
        campaign.characters[index].status.grant_perk(perk);
        campaign.subtract_value(CampaignValue::Amulets, cost);
        debug_assert!(
            (0..=MAXIMUM_AMULETS_NUMBER).contains(&campaign.get_value(CampaignValue::Amulets)),
            "a purchase left the clover counter outside the range its cap documents"
        );
        self.set_pc_perk(character_idx, perk);
    }

    /// Buy one nine-node skill-tree node.
    ///
    /// [`crate::campaign::Campaign::purchase_skill`] is the sole authority for
    /// price, ownership, prerequisites, the death-save floor and the purse
    /// cap.  The legacy flat-perk command and this one share the same campaign
    /// records and therefore the same purchased flags.  Legacy nodes are
    /// stamped onto live PCs through the existing `set_pc_perk` path.  The five
    /// new nodes are campaign progression: health and movement authorization
    /// are stamped at spawn and on purchase, while speed, walking noise and
    /// Listen radius are derived at their consuming seams in
    /// [`crate::engine::skill_effects`].
    pub(crate) fn campaign_purchase_skill(&mut self, character_idx: u16, node: SkillNode) {
        let result = self
            .mission_domain
            .campaign
            .purchase_skill(character_idx, node);
        if let Err(state) = result {
            tracing::warn!(
                character_idx,
                ?node,
                ?state,
                "skill purchase rejected by the campaign authority"
            );
            return;
        }
        if let Some(perk) = node.legacy_perk() {
            self.set_pc_perk(character_idx, perk);
        }
        // Spawn stamped the nodes the character already owned.  A node bought
        // mid-mission reaches the live copies here; the speed, noise and Listen
        // effects need no stamp because their seams read the campaign directly.
        for (_, pc) in self.world.entities.pcs_mut() {
            if pc.pc.campaign_description_index == Some(u32::from(character_idx)) {
                super::skill_effects::apply_purchased_node(&mut pc.pc, node);
            }
        }
    }

    /// Stamp an already-purchased perk onto every live copy of a campaign
    /// character in the current mission.
    ///
    /// Identity is `PcData::campaign_description_index`, the same key the
    /// mission team uses; character profiles are not identities because many
    /// peasants share one.  The effect is applied through the existing
    /// `set_keep_moving_in_combat` / `set_auto_loot` /
    /// `set_no_friendly_fire_damage` / `set_no_friendly_fire_knockback` bodies
    /// so the immediate path and the command path cannot drift.
    fn set_pc_perk(&mut self, character_idx: u16, perk: Perk) {
        let live: Vec<EntityId> = self
            .world
            .entities
            .pcs()
            .filter(|(_, pc)| pc.pc.campaign_description_index == Some(u32::from(character_idx)))
            .map(|(id, _)| EntityId::from(id))
            .collect();
        match perk {
            Perk::KeepMovingInCombat => self.set_keep_moving_in_combat(&live, true),
            Perk::AutoLoot => self.set_auto_loot(&live, true),
            Perk::NoFriendlyFireDamage => self.set_no_friendly_fire_damage(&live, true),
            Perk::NoFriendlyFireKnockback => self.set_no_friendly_fire_knockback(&live, true),
        }
    }
}

#[cfg(test)]
#[path = "commands/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "commands/coop_tests.rs"]
mod coop_tests;
