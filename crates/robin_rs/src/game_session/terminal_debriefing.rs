//! Frame-driven mission-end popup, debriefing renderer, and load picker.
//!
//! The complete sequence is retained across outer graphical frames so network,
//! replay, and HTTP services continue draining while mission-end UI is open.

use super::interactive::{
    MissionAudio, MissionInput, MissionPresentation, MissionResources, MissionUi,
};
use super::*;
use crate::game::Game;
use crate::ingame_menu::modal_net::ModalDismissalGate;
use crate::ingame_menu::widget_bridge::ModalScreenIo;
use crate::ingame_menu::widget_bridge::default_modal_cursor;

/// The wire index describes a dialog answer, never filesystem authority. Only
/// a locally accepted selection can bind it to this store's live generation.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct TerminalLoadSelection {
    wire_slot: u32,
    handle: crate::savegame::SlotHandle,
}

impl TerminalLoadSelection {
    fn capture(manager: &crate::savegame::SaveGameManager, slot: u32) -> Result<Self, String> {
        Ok(Self {
            wire_slot: slot,
            handle: manager
                .slot_handle(slot as usize)
                .map_err(|error| format!("terminal load selection rejected: {error:#}"))?,
        })
    }

    fn resolve(
        self,
        manager: &crate::savegame::SaveGameManager,
        wire_slot: usize,
    ) -> Result<crate::savegame::SlotHandle, String> {
        if self.wire_slot as usize != wire_slot {
            return Err(
                "terminal load decision does not match the retained local selection".into(),
            );
        }
        manager
            .resolve_handle(&self.handle)
            .map_err(|error| format!("terminal load selection expired: {error:#}"))?;
        Ok(self.handle)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum TerminalLoadTarget {
    Local(crate::savegame::SlotHandle),
    AuthoritativeSnapshot,
    ReplayContinuation,
}

fn terminal_load_target(
    manager: &crate::savegame::SaveGameManager,
    selection: Option<TerminalLoadSelection>,
    wire_slot: usize,
    playing_back: bool,
    is_client: bool,
) -> Result<TerminalLoadTarget, String> {
    if playing_back {
        return Ok(TerminalLoadTarget::ReplayContinuation);
    }
    if is_client {
        return Ok(TerminalLoadTarget::AuthoritativeSnapshot);
    }
    selection
        .ok_or_else(|| "terminal load decision has no local selection authority".to_owned())?
        .resolve(manager, wire_slot)
        .map(TerminalLoadTarget::Local)
}

/// The request a locally accepted terminal `Load` queues. The picker's pinned
/// selection binds the live catalogue generation, and the mission id travels
/// with the request so a save from another campaign position is routed through
/// the session reload boundary. `None` is a recorded load, whose restore owns
/// its own boundary and queues nothing here.
fn terminal_debriefing_load_request(
    manager: &crate::savegame::SaveGameManager,
    local_load: Option<TerminalLoadSelection>,
    wire_slot: usize,
    mission_id: u32,
    playing_back: bool,
    is_client: bool,
) -> Result<Option<SaveLoadRequest>, String> {
    match terminal_load_target(manager, local_load, wire_slot, playing_back, is_client)? {
        TerminalLoadTarget::Local(slot) => Ok(Some(SaveLoadRequest::Load {
            slot: Some(slot),
            mission_id,
        })),
        TerminalLoadTarget::AuthoritativeSnapshot => {
            unreachable!("client load must retain its terminal snapshot-wait phase")
        }
        TerminalLoadTarget::ReplayContinuation => Ok(None),
    }
}

/// The debriefing content rebuilt when the load picker is cancelled. Kept
/// separate from the renderer-bound picker close so the resume page can be
/// bound in a unit test; the body is never consumed a line at a time.
fn load_picker_cancel_content<'a>(
    page: &'a TerminalDebriefingPage,
    body: String,
    was_on_stat: bool,
) -> crate::ingame_menu::DebriefingContent<'a> {
    crate::ingame_menu::DebriefingContent {
        body,
        stat: Some(&page.mission_stat),
        mission_length_seconds: page.mission_length,
        end: page.end,
        restart_allowed: page.restart_allowed,
        quick_load_key: page.quick_load_key,
        restart_snapshot_exists: page.restart_snapshot_exists,
        start_at_stat: was_on_stat,
    }
}

fn load_picker_cancelled_phase(
    page: &TerminalDebriefingPage,
    resources: &crate::ingame_menu::IngameMenuResources,
    body: String,
    was_on_stat: bool,
) -> TerminalDebriefingPhase {
    TerminalDebriefingPhase::Debriefing(crate::ingame_menu::DebriefingModalState::new(
        resources,
        load_picker_cancel_content(page, body, was_on_stat),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum TerminalDebriefingAction {
    Continue,
    LoadRestart,
    Load { slot: usize, mission_id: u32 },
    EmergencyExit,
}

fn terminal_debriefing_action(
    outcome: &SettledDebriefingOutcome,
    mission_id: u32,
) -> TerminalDebriefingAction {
    match outcome {
        SettledDebriefingOutcome::Ok => TerminalDebriefingAction::Continue,
        SettledDebriefingOutcome::Restart => TerminalDebriefingAction::LoadRestart,
        SettledDebriefingOutcome::Load { slot } => TerminalDebriefingAction::Load {
            slot: *slot,
            mission_id,
        },
        SettledDebriefingOutcome::EmergencyEnd => TerminalDebriefingAction::EmergencyExit,
    }
}

fn mission_completion_clock() -> (Option<i64>, Option<u64>) {
    // This runs on ordinary browser frames too; std's wasm SystemTime panics.
    let Ok(duration) = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH) else {
        return (None, None);
    };
    (
        i64::try_from(duration.as_secs()).ok(),
        u64::try_from(duration.as_nanos()).ok(),
    )
}

/// An aborted mission is not a victory, so it reads the level's lose table.
/// The mission script selected the retreat entry there through
/// `ChooseVictoryDefeatText`, exactly as a scripted retreat does.
fn debriefing_text_table_id(
    end: crate::ingame_menu::MissionEndKind,
    win_table_id: i32,
    lose_table_id: i32,
) -> i32 {
    if end.is_won() {
        win_table_id
    } else {
        lose_table_id
    }
}

fn leaderboard_outcome(
    exit_code: GameCode,
) -> Option<crate::leaderboard_mission_end::MissionEndOutcome> {
    match exit_code {
        GameCode::LevelSucceeded => Some(crate::leaderboard_mission_end::MissionEndOutcome::Won),
        GameCode::LevelFailed => Some(crate::leaderboard_mission_end::MissionEndOutcome::Lost),
        GameCode::LevelInterrupted => {
            Some(crate::leaderboard_mission_end::MissionEndOutcome::Interrupted)
        }
        GameCode::LevelInProgress
        | GameCode::LevelNext
        | GameCode::LevelRestart
        | GameCode::Quit
        | GameCode::LevelLoad
        | GameCode::LevelSave => None,
    }
}

/// Recorded terminal commands are authoritative, including their clock and
/// nonce. Only live play may produce another command at this host boundary.
pub(super) fn stage_terminal_campaign_update(
    playing_back: bool,
    transport: &crate::host::HostTransport,
    frame: &mut MissionFrame,
    exit_code: GameCode,
    difficulty: robin_engine::player_profile::DifficultyLevel,
    current_attempt_sequence: u64,
) -> u64 {
    if playing_back || transport.local_seat() != engine_player_command::PlayerId::HOST {
        // A multiplayer echo can be a pre-command already applied before this
        // tick. Its debrief is ready now; a post-command (or later echo) still
        // needs the normal attempt-sequence advancement gate.
        let applied = frame
            .commands()
            .iter()
            .filter(|input| {
                matches!(
                    &input.command,
                    PlayerCommand::ApplyQuitMissionUpdates { .. }
                )
            })
            .count();
        assert!(
            applied <= 1,
            "one mission frame cannot contain multiple terminal updates"
        );
        return if applied == 1 {
            current_attempt_sequence
                .checked_sub(1)
                .expect("applied terminal command must advance the campaign attempt sequence")
        } else {
            current_attempt_sequence
        };
    }
    let (completed_at_unix_seconds, campaign_run_nonce) = mission_completion_clock();
    dispatch_local_command(
        transport,
        &mut frame.stage_post_commands(),
        &PlayerCommand::ApplyQuitMissionUpdates {
            exit_code,
            difficulty,
            completed_at_unix_seconds,
            campaign_run_nonce,
        },
    );
    current_attempt_sequence
}

fn terminal_campaign_update_applied(current_sequence: u64, previous_sequence: u64) -> bool {
    current_sequence > previous_sequence
}

/// True when the authoritative terminal update is already part of the state a
/// reconnecting peer adopted, so no later echo will advance the sequence.
fn terminal_update_already_in_state(
    campaign: &robin_engine::campaign::Campaign,
    previous_sequence: u64,
) -> bool {
    if campaign.mission_attempt_sequence != previous_sequence {
        return false;
    }
    let Some(mission_index) = campaign.current_mission_idx else {
        return false;
    };
    campaign
        .mission_attempts(mission_index)
        .and_then(|attempts| attempts.last())
        .is_some_and(|attempt| attempt.sequence() == previous_sequence)
}

struct TerminalDebriefingPage {
    kind: engine_player_command::ModalKind,
    body: String,
    mission_length: u32,
    quick_load_key: Option<winit::keyboard::KeyCode>,
    restart_allowed: bool,
    restart_snapshot_exists: bool,
    mission_id: u32,
    end: crate::ingame_menu::MissionEndKind,
    mission_stat: robin_engine::mission_stat::MissionStat,
}

enum TerminalDebriefingPhase {
    /// The mission-end page. It is the first boundary a seat acknowledges: the
    /// title card that used to precede it asked a question both answers routed
    /// past, and the page repeats its title.
    Debriefing(crate::ingame_menu::DebriefingModalState),
    LoadPicker {
        picker: crate::ingame_menu::SavePickerModalState,
        body: String,
        was_on_stat: bool,
    },
    AwaitingFinalAuthority,
    LeaderboardPendingStart {
        outcome: SettledDebriefingOutcome,
    },
    AwaitingLeaderboard {
        outcome: SettledDebriefingOutcome,
    },
    /// Keep the old terminal engine paused even if the host's prepare packet
    /// arrives after this peer finishes its leaderboard. Network ingress stays
    /// active and the input phase consumes the eventual committed transition.
    AwaitingSnapshot,
}

pub(super) struct TerminalDebriefingState {
    decisions: super::session_policy::TerminalDecisionOrder,
    final_dismissal: ModalDismissalGate,
    exit_code: GameCode,
    page: TerminalDebriefingPage,
    phase: TerminalDebriefingPhase,
    leaderboard_preparation: Option<super::leaderboard_runtime::MissionEndPreparation>,
    local_load: Option<TerminalLoadSelection>,
    /// When this peer started waiting for the commit that confirms the mission
    /// end. A wait with no deadline froze the whole session (audit item 1), so
    /// the wait is bounded and its expiry names itself.
    snapshot_wait_since: Option<std::time::Instant>,
    /// The derived wait budget for the confirming commit. Held per state so
    /// the host can use the exact wire size of the transition it prepared.
    snapshot_confirm_budget: std::time::Duration,
    http_result: Option<(
        engine_player_command::ModalKind,
        engine_player_command::DialogResult,
    )>,
}

/// Terminal command staged by the host but not yet observed in the engine.
/// Multiplayer may echo this command several frames later, so presentation
/// and profile promotion wait for the campaign attempt sequence to advance.
pub(super) struct PendingTerminalDebriefing {
    exit_code: GameCode,
    terminal_mission_id: u32,
    previous_attempt_sequence: u64,
}

impl PendingTerminalDebriefing {
    /// Built by any tick that ends the mission — a live frame and a stepped one
    /// alike — so both reach the same campaign handoff and the same page.
    pub(super) fn new(
        exit_code: GameCode,
        terminal_mission_id: u32,
        previous_attempt_sequence: u64,
    ) -> Self {
        Self {
            exit_code,
            terminal_mission_id,
            previous_attempt_sequence,
        }
    }

    /// The campaign sequence the ending tick observed before staging its
    /// completion; the page opens once the applied sequence has passed it.
    pub(super) fn previous_attempt_sequence(&self) -> u64 {
        self.previous_attempt_sequence
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalDebriefingProgress {
    Inactive,
    Pending,
    Complete,
    EmergencyExit,
    /// The snapshot that confirms the mission end never committed. Leaving the
    /// session is the only honest outcome: the authority that could confirm it
    /// is gone, and waiting is what froze the screen the audit called out.
    SnapshotUnconfirmed,
}

/// Margin granted past the host's authoritative commit deadline so this peer
/// never declares the mission end unconfirmed while the host still holds the
/// transition as valid.
const SNAPSHOT_CONFIRM_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// What the leaderboard handoff asks its caller to do after the phase moves.
enum LeaderboardPreparationStep {
    Pending,
    Started(super::leaderboard_runtime::MissionEndPreparation),
}

enum LeaderboardCompletionStep {
    Pending,
    BeginExit,
    WaitForSnapshot,
    Settled(SettledDebriefingOutcome),
}

/// Wait budget for the commit that confirms the mission end.
///
/// The host publishes the transition as it finishes its debriefing and commits
/// it under `robin_engine::multiplayer::transition_budget(wire_bytes)` — a 60 s
/// floor plus a payload allowance. A client waits for that same commit, so its
/// budget must be derived from the host's: a fixed 30 s wait let a client eject
/// while the host still considered the commit valid. The margin keeps the peer
/// strictly behind the host's own deadline. Both sides used to wait forever,
/// which froze the session with the mission pinned to `LevelInProgress` and no
/// screen (audit item 1); this is a wait on the session's own boundary, not on a
/// player's decision.
fn snapshot_confirm_budget(wire_bytes: u64) -> std::time::Duration {
    robin_engine::multiplayer::transition_budget(wire_bytes) + SNAPSHOT_CONFIRM_MARGIN
}

/// Explicit owners borrowed by the blocking terminal graphical flow.
pub(super) struct TerminalDebriefingContext<'a> {
    pub(super) tick_exit_code: Option<GameCode>,
    pub(super) playing_back: bool,
    pub(super) host: &'a mut Host,
    pub(super) game: &'a mut Game,
    pub(super) manager: &'a mut robin_engine::engine_manager::EngineManager,
    pub(super) assets: &'a robin_engine::engine::LevelAssets,
    pub(super) window: &'a mut GameWindow,
    pub(super) callbacks: &'a mut RustCallbacks,
    pub(super) input: &'a mut MissionInput,
    pub(super) audio: &'a mut MissionAudio,
    pub(super) resources: &'a mut MissionResources,
    pub(super) ui: &'a mut MissionUi,
    pub(super) leaderboard: &'a mut Option<super::leaderboard_runtime::MissionLeaderboardRuntime>,
    pub(super) presentation: &'a mut MissionPresentation,
    pub(super) frame: &'a mut MissionFrame,
}

fn terminal_debriefing_page(
    context: &mut TerminalDebriefingContext<'_>,
    end: crate::ingame_menu::MissionEndKind,
    terminal_mission_id: u32,
) -> TerminalDebriefingPage {
    let index = context.manager.engine.mission().victory_defeat_id as usize;
    let kind = engine_player_command::ModalKind::FinalDebriefing {
        text_id: engine_player_command::DebriefingTextId::from_outcome(end.is_won(), index),
    };
    let mut body = if let Some(descriptors) = context.resources.level_descriptors.as_ref() {
        let table_id = debriefing_text_table_id(
            end,
            descriptors.debriefing.win_text_table_id,
            descriptors.debriefing.lose_text_table_id,
        );
        match context.resources.text.get_string(table_id, index) {
            Ok(text) => text.to_string(),
            Err(error) => {
                tracing::warn!(
                    "Debriefing text lookup failed (table={table_id}, index={index}): {error}"
                );
                "Invalid debriefing ID...".to_string()
            }
        }
    } else {
        tracing::warn!("Debriefing text lookup: level descriptors unavailable");
        "No dynamic resources for this level...".to_string()
    };
    if end.is_won()
        && context
            .host
            .frontend
            .preferences()
            .gameplay_config()
            .show_achievement_debrief
        && let Some(results) = context.manager.engine.mission_achievement_results()
    {
        body.push_str("\n\n");
        body.push_str(&crate::achievement_hud::format_attempt_summary(*results));
    }
    let mission_length = <RustCallbacks as crate::game::GameCallbacks>::get_current_playing_time(
        context.callbacks,
        context.manager.engine.campaign(),
    );
    let quick_load_key = context.input.translator.get_binding(GameKey::QuickLoad1);
    let restart_snapshot_exists =
        context.ui.restart_allowed && context.callbacks.save_manager.has_restart_save();
    let restart_allowed = context.ui.restart_allowed;
    TerminalDebriefingPage {
        kind,
        body,
        mission_length,
        quick_load_key,
        restart_allowed,
        restart_snapshot_exists,
        mission_id: terminal_mission_id,
        end,
        mission_stat: context.manager.engine.mission_stat().clone(),
    }
}

impl TerminalDebriefingState {
    pub(super) fn awaiting_snapshot(&self) -> bool {
        matches!(self.phase, TerminalDebriefingPhase::AwaitingSnapshot)
    }

    /// Whether the wait for the confirmation commit has outlived its budget.
    /// `now` is a parameter so the test does not have to sleep through it.
    fn snapshot_wait_expired(&self, now: std::time::Instant) -> bool {
        self.snapshot_wait_since
            .is_some_and(|since| now.duration_since(since) >= self.snapshot_confirm_budget)
    }

    fn await_remote_snapshot(
        &mut self,
        outcome: &SettledDebriefingOutcome,
        playing_back: bool,
        local_seat: engine_player_command::PlayerId,
    ) -> bool {
        if playing_back
            || local_seat == engine_player_command::PlayerId::HOST
            || !matches!(
                outcome,
                SettledDebriefingOutcome::Load { .. }
                    | SettledDebriefingOutcome::Ok
                    | SettledDebriefingOutcome::Restart
                    | SettledDebriefingOutcome::EmergencyEnd
            )
        {
            return false;
        }
        // A locally proposed index cannot authorize this peer's file, even
        // when the host eventually chooses the same numeric answer.
        self.local_load = None;
        self.phase = TerminalDebriefingPhase::AwaitingSnapshot;
        self.snapshot_wait_since = Some(std::time::Instant::now());
        true
    }

    fn new(
        context: &mut TerminalDebriefingContext<'_>,
        exit_code: GameCode,
        page: TerminalDebriefingPage,
        leaderboard_preparation: super::leaderboard_runtime::MissionEndPreparation,
    ) -> Self {
        let resources = context
            .resources
            .menu
            .as_ref()
            .expect("terminal modal resources were checked before state construction");
        let phase = Self::debriefing_phase(&page, resources);
        Self {
            final_dismissal: ModalDismissalGate::default(),
            decisions: super::session_policy::TerminalDecisionOrder::new(match page.kind {
                engine_player_command::ModalKind::FinalDebriefing { text_id } => text_id,
                _ => unreachable!("terminal page identity"),
            }),
            exit_code,
            page,
            phase,
            leaderboard_preparation: Some(leaderboard_preparation),
            local_load: None,
            snapshot_wait_since: None,
            snapshot_confirm_budget: snapshot_confirm_budget(0),
            http_result: None,
        }
    }

    pub(super) fn current_kind(&self) -> Option<engine_player_command::ModalKind> {
        self.decisions.current_kind()
    }

    /// What this peer is presenting, and the results the page accepts.
    ///
    /// `/state` publishes this instead of a second description of the screen:
    /// the decision order is the same value `queue_http_result` validates a
    /// command against, so a client that reads it and sends one of these
    /// results cannot be told its modal changed underneath it.
    pub(super) fn presentation(&self) -> Option<serde_json::Value> {
        let kind = self.current_kind()?;
        Some(serde_json::json!({
            "kind": kind,
            "results": ["Completed", "Restart", "Aborted", "Load"],
        }))
    }

    pub(super) fn queue_http_result(
        &mut self,
        kind: engine_player_command::ModalKind,
        result: engine_player_command::DialogResult,
        save_manager: Option<&crate::savegame::SaveGameManager>,
    ) -> Result<(), String> {
        let current = self.current_kind().ok_or_else(|| {
            "terminal narrative is complete; leaderboard presentation is not an authoritative modal"
                .to_owned()
        })?;
        if current != kind {
            return Err(format!(
                "terminal modal changed from {} to {} before dismissal was applied",
                serde_json::to_string(&kind).expect("ModalKind serializes"),
                serde_json::to_string(&current).expect("ModalKind serializes")
            ));
        }
        if self.http_result.is_some() || self.final_dismissal.is_pending() {
            return Err(
                "terminal modal already retains a local decision pending publication or authority"
                    .to_owned(),
            );
        }
        if let engine_player_command::DialogResult::Load { slot } = result {
            let manager = save_manager.ok_or_else(|| {
                "terminal load dismissal requires the local save catalog".to_owned()
            })?;
            self.local_load = Some(TerminalLoadSelection::capture(manager, slot)?);
        }
        self.http_result = Some((kind, result));
        Ok(())
    }

    fn debriefing_phase(
        page: &TerminalDebriefingPage,
        resources: &crate::ingame_menu::IngameMenuResources,
    ) -> TerminalDebriefingPhase {
        TerminalDebriefingPhase::Debriefing(crate::ingame_menu::DebriefingModalState::new(
            resources,
            crate::ingame_menu::DebriefingContent {
                body: page.body.clone(),
                stat: Some(&page.mission_stat),
                mission_length_seconds: page.mission_length,
                end: page.end,
                restart_allowed: page.restart_allowed,
                quick_load_key: page.quick_load_key,
                restart_snapshot_exists: page.restart_snapshot_exists,
                start_at_stat: false,
            },
        ))
    }

    fn modal_net<'a>(
        context: &'a TerminalDebriefingContext<'_>,
        kind: engine_player_command::ModalKind,
    ) -> Option<crate::ingame_menu::ModalNet<'a>> {
        context.host.transport.net().map(|net| {
            crate::ingame_menu::ModalNet::new(
                net,
                kind,
                context.host.transport.local_seat() == engine_player_command::PlayerId::HOST,
            )
        })
    }

    /// The phase half of accepting the final debriefing decision.
    ///
    /// The frame command and game operation stay in `finish_final_decision`.
    /// Keeping the phase choice here lets the phase chain be driven without a
    /// window or renderer; `tick` calls the same method.
    ///
    /// `Some` is a single-player emergency end, which has no leaderboard phase.
    /// `None` means the phase now waits for the mission-end leaderboard (and in
    /// co-op, the `CampaignExit` snapshot that confirms it).
    fn settle_final_decision(
        &mut self,
        result: engine_player_command::DialogResult,
        net_available: bool,
    ) -> Option<SettledDebriefingOutcome> {
        self.decisions
            .accept(&self.page.kind)
            .unwrap_or_else(|error| panic!("terminal final admission: {error}"));
        self.final_dismissal.retire();
        let outcome = final_debriefing_outcome_from_replay(result);
        if matches!(&outcome, SettledDebriefingOutcome::EmergencyEnd) && !net_available {
            return Some(outcome);
        }
        self.phase = TerminalDebriefingPhase::LeaderboardPendingStart { outcome };
        None
    }

    /// Hand presentation to the mission-end leaderboard once no other UI task
    /// owns the screen. The returned preparation is the same one-shot value
    /// `tick` installs as the leaderboard UI task.
    fn start_leaderboard(&mut self, ui_task_active: bool) -> LeaderboardPreparationStep {
        if ui_task_active {
            return LeaderboardPreparationStep::Pending;
        }
        let preparation = self.leaderboard_preparation.take().unwrap_or_else(|| {
            panic!("terminal leaderboard preparation disappeared before presentation")
        });
        let TerminalDebriefingPhase::LeaderboardPendingStart { outcome } = std::mem::replace(
            &mut self.phase,
            TerminalDebriefingPhase::AwaitingFinalAuthority,
        ) else {
            unreachable!()
        };
        self.phase = TerminalDebriefingPhase::AwaitingLeaderboard { outcome };
        LeaderboardPreparationStep::Started(preparation)
    }

    /// Decide what the leaderboard handoff settles into. A host that won or
    /// aborted a networked mission begins the campaign-exit transition and
    /// holds in `AwaitingSnapshot`; the commit itself is applied by the outer
    /// frame loop, not by this phase machine.
    fn finish_leaderboard(
        &mut self,
        leaderboard_active: bool,
        playing_back: bool,
        local_seat: engine_player_command::PlayerId,
        net_available: bool,
    ) -> LeaderboardCompletionStep {
        if leaderboard_active {
            return LeaderboardCompletionStep::Pending;
        }
        let TerminalDebriefingPhase::AwaitingLeaderboard { outcome } = std::mem::replace(
            &mut self.phase,
            TerminalDebriefingPhase::AwaitingFinalAuthority,
        ) else {
            unreachable!()
        };
        if !playing_back
            && matches!(
                outcome,
                SettledDebriefingOutcome::Ok | SettledDebriefingOutcome::EmergencyEnd
            )
            && local_seat == engine_player_command::PlayerId::HOST
            && net_available
        {
            self.phase = TerminalDebriefingPhase::AwaitingSnapshot;
            self.snapshot_wait_since = Some(std::time::Instant::now());
            return LeaderboardCompletionStep::BeginExit;
        }
        if self.await_remote_snapshot(&outcome, playing_back, local_seat) {
            return LeaderboardCompletionStep::WaitForSnapshot;
        }
        LeaderboardCompletionStep::Settled(outcome)
    }

    fn finish_final_decision(
        &mut self,
        context: &mut TerminalDebriefingContext<'_>,
        result: engine_player_command::DialogResult,
    ) -> TerminalDebriefingProgress {
        let emergency = self.settle_final_decision(result, context.host.transport.net().is_some());
        context
            .frame
            .modal_dismissals
            .push(engine_player_command::PlayerCommand::ModalDismiss {
                kind: self.page.kind.clone(),
                result,
            });
        if let Some(outcome) = emergency {
            context.game.operation.set(self.exit_code);
            return if apply_terminal_debriefing_action(
                context,
                &outcome,
                self.page.mission_id,
                self.local_load.take(),
            ) {
                TerminalDebriefingProgress::EmergencyExit
            } else {
                TerminalDebriefingProgress::Complete
            };
        }
        TerminalDebriefingProgress::Pending
    }

    fn poll_authoritative_decision(
        context: &TerminalDebriefingContext<'_>,
        kind: engine_player_command::ModalKind,
        dismissal: &mut ModalDismissalGate,
    ) -> Option<engine_player_command::DialogResult> {
        dismissal.poll(Self::modal_net(context, kind).as_ref())
    }

    fn publish_or_accept_local(
        context: &TerminalDebriefingContext<'_>,
        kind: engine_player_command::ModalKind,
        result: engine_player_command::DialogResult,
        dismissal: &mut ModalDismissalGate,
    ) -> Option<engine_player_command::DialogResult> {
        dismissal.request(result, Self::modal_net(context, kind).as_ref())
    }

    fn tick(&mut self, context: &mut TerminalDebriefingContext<'_>) -> TerminalDebriefingProgress {
        if let Some((kind, result)) = self.http_result.take() {
            if kind == self.page.kind {
                if let TerminalDebriefingPhase::LoadPicker { picker, .. } = &mut self.phase {
                    picker.close(&mut context.presentation.renderer);
                }
                if let Some(result) =
                    Self::publish_or_accept_local(context, kind, result, &mut self.final_dismissal)
                {
                    return self.finish_final_decision(context, result);
                }
                self.phase = TerminalDebriefingPhase::AwaitingFinalAuthority;
                return TerminalDebriefingProgress::Pending;
            }
            panic!("validated terminal HTTP modal kind changed before tick")
        }

        match &mut self.phase {
            TerminalDebriefingPhase::Debriefing(_) => self.tick_debriefing_page(context),
            TerminalDebriefingPhase::LoadPicker { .. } => self.tick_load_picker(context),
            TerminalDebriefingPhase::AwaitingFinalAuthority => {
                if let Some(result) = Self::poll_authoritative_decision(
                    context,
                    self.page.kind.clone(),
                    &mut self.final_dismissal,
                ) {
                    self.finish_final_decision(context, result)
                } else {
                    TerminalDebriefingProgress::Pending
                }
            }
            TerminalDebriefingPhase::LeaderboardPendingStart { .. } => {
                let LeaderboardPreparationStep::Started(preparation) =
                    self.start_leaderboard(context.ui.active_ui_task.is_some())
                else {
                    return TerminalDebriefingProgress::Pending;
                };
                tracing::debug!(
                    active_scripted_modal = context.ui.active_modal.is_some(),
                    pending_scripted_modals = ?context.host.effects.pending_modal_kinds(),
                    pending_mission_state = context.host.effects.has_signal(crate::host::HostSignal::MissionStatePopup),
                    "terminal flow handing presentation to mission-end leaderboard"
                );
                context.ui.active_ui_task =
                    Some(super::ui_task_state::ActiveUiTask::MissionEndLeaderboard(
                        super::leaderboard_runtime::MissionEndLeaderboardTaskState::new(
                            preparation,
                            context.callbacks.application_context(),
                        ),
                    ));
                TerminalDebriefingProgress::Pending
            }
            TerminalDebriefingPhase::AwaitingLeaderboard { .. } => {
                match self.finish_leaderboard(
                    context
                        .ui
                        .active_ui_task
                        .as_ref()
                        .is_some_and(|task| task.is_mission_end_leaderboard()),
                    context.playing_back,
                    context.host.transport.local_seat(),
                    context.host.transport.net().is_some(),
                ) {
                    LeaderboardCompletionStep::Pending => TerminalDebriefingProgress::Pending,
                    LeaderboardCompletionStep::BeginExit => {
                        let engine_bytes = context.manager.engine.encode_native_snapshot();
                        let wire_bytes = engine_bytes.len() as u64;
                        let id = context
                            .host
                            .transport
                            .net()
                            .expect("host net checked by the leaderboard phase step")
                            .begin_campaign_exit_transition(self.exit_code, engine_bytes)
                            .expect("failed to begin multiplayer mission completion");
                        context.host.transport.prepare_snapshot_transition(
                            crate::host::PendingSnapshotTransition::new(
                                id,
                                crate::host::PendingSnapshotTransitionPayload::CampaignExit {
                                    exit_code: self.exit_code,
                                    engine: None,
                                },
                                wire_bytes,
                            ),
                        );
                        self.snapshot_confirm_budget = snapshot_confirm_budget(wire_bytes);
                        context.game.operation.set(GameCode::LevelInProgress);
                        TerminalDebriefingProgress::Pending
                    }
                    LeaderboardCompletionStep::WaitForSnapshot => {
                        context.game.operation.set(GameCode::LevelInProgress);
                        TerminalDebriefingProgress::Pending
                    }
                    LeaderboardCompletionStep::Settled(outcome) => {
                        context.game.operation.set(self.exit_code);
                        if apply_terminal_debriefing_action(
                            context,
                            &outcome,
                            self.page.mission_id,
                            self.local_load.take(),
                        ) {
                            TerminalDebriefingProgress::EmergencyExit
                        } else {
                            TerminalDebriefingProgress::Complete
                        }
                    }
                }
            }
            TerminalDebriefingPhase::AwaitingSnapshot => {
                // The commit is the authority's confirmation of the mission end.
                // A peer that never sees it — because the authority died, or the
                // transition never committed — used to wait here forever with the
                // mission pinned to `LevelInProgress` and nothing on screen.
                // Replay never enters this hold; its recorded restore may already
                // have run before this phase.
                if self.snapshot_wait_expired(std::time::Instant::now()) {
                    let since = self
                        .snapshot_wait_since
                        .expect("awaiting the snapshot commit without a start");
                    let waited = since.elapsed();
                    crate::observability::event(
                        crate::observability::EventKind::SessionFailed,
                        format!(
                            "multiplayer: mission end was never confirmed after {:.0}s; leaving the session",
                            waited.as_secs_f64()
                        ),
                    )
                    .warn()
                    .field("waited_ms", waited.as_millis() as u64)
                    .field("budget_ms", self.snapshot_confirm_budget.as_millis() as u64)
                    .record();
                    return TerminalDebriefingProgress::SnapshotUnconfirmed;
                }
                TerminalDebriefingProgress::Pending
            }
        }
    }

    /// `Debriefing` phase of [`Self::tick`].
    fn tick_debriefing_page(
        &mut self,
        context: &mut TerminalDebriefingContext<'_>,
    ) -> TerminalDebriefingProgress {
        if let Some(result) =
            pop_matching_dismissal(&mut context.frame.replay_modal_dismissals, &self.page.kind)
        {
            return self.finish_final_decision(context, result);
        }
        if let Some(result) = Self::poll_authoritative_decision(
            context,
            self.page.kind.clone(),
            &mut self.final_dismissal,
        ) {
            return self.finish_final_decision(context, result);
        }
        let TerminalDebriefingPhase::Debriefing(state) = &mut self.phase else {
            unreachable!("tick_debriefing_page runs only in the Debriefing phase");
        };
        // The click is published and the session owns the outcome until the
        // authoritative decision arrives. The page then says whom it is waiting
        // for — the same words, and the same seat set, as a scripted story page
        // — instead of accepting a second decision on top of the first.
        if self.final_dismissal.is_pending() {
            let message = Self::modal_net(context, self.page.kind.clone()).map_or_else(
                || "Waiting for the host to continue...".to_owned(),
                |net| net.waiting_message(),
            );
            let resources = context
                .resources
                .menu
                .as_ref()
                .expect("terminal debriefing resources disappeared");
            let cursor = default_modal_cursor(
                &mut context.presentation.sprites.cursor_renderer,
                &mut context.resources.cursor,
                &context.presentation.renderer,
            );
            state.show_waiting(
                &mut ModalScreenIo {
                    window: context.window,
                    renderer: &mut context.presentation.renderer,
                    resources,
                    cursor: Some(&cursor),
                },
                message,
            );
            return TerminalDebriefingProgress::Pending;
        }
        let resources = context
            .resources
            .menu
            .as_ref()
            .expect("terminal debriefing resources disappeared");
        let cursor = default_modal_cursor(
            &mut context.presentation.sprites.cursor_renderer,
            &mut context.resources.cursor,
            &context.presentation.renderer,
        );
        let Some(outcome) = state.tick(&mut ModalScreenIo {
            window: context.window,
            renderer: &mut context.presentation.renderer,
            resources,
            cursor: Some(&cursor),
        }) else {
            return TerminalDebriefingProgress::Pending;
        };
        if let DebriefingOutcome::LoadAttempt { body, was_on_stat } = outcome {
            let detailed_metadata = context
                .host
                .application_context()
                .with_active_profile(|profile| profile.gameplay_config.detailed_save_metadata)
                .unwrap_or_else(|error| {
                    panic!("terminal debriefing load picker requires an active profile: {error}")
                });
            self.phase = TerminalDebriefingPhase::LoadPicker {
                picker: crate::ingame_menu::SavePickerModalState::new(
                    context.window,
                    &context.presentation.renderer,
                    &mut context.callbacks.save_manager,
                    crate::ingame_menu::SavePickerConfig {
                        mode: crate::ingame_menu::SaveLoadMode::Load,
                        mission_id: None,
                        detailed_metadata,
                        multiplayer_connected: context.host.transport.net().is_some(),
                        previews: true,
                    },
                ),
                body,
                was_on_stat,
            };
            return TerminalDebriefingProgress::Pending;
        }
        let settled = match outcome {
            DebriefingOutcome::Ok => SettledDebriefingOutcome::Ok,
            DebriefingOutcome::Restart => SettledDebriefingOutcome::Restart,
            DebriefingOutcome::EmergencyEnd => SettledDebriefingOutcome::EmergencyEnd,
            DebriefingOutcome::LoadAttempt { .. } => unreachable!(),
        };
        let result = final_debriefing_result(&settled);
        if let Some(result) = Self::publish_or_accept_local(
            context,
            self.page.kind.clone(),
            result,
            &mut self.final_dismissal,
        ) {
            self.finish_final_decision(context, result)
        } else {
            // Stay on the page: it is still on screen, and the next tick draws
            // it as a wait that names the seats the barrier counts instead of
            // leaving a frozen page that accepts nothing.
            TerminalDebriefingProgress::Pending
        }
    }

    /// `LoadPicker` phase of [`Self::tick`].
    fn tick_load_picker(
        &mut self,
        context: &mut TerminalDebriefingContext<'_>,
    ) -> TerminalDebriefingProgress {
        let TerminalDebriefingPhase::LoadPicker {
            picker,
            body,
            was_on_stat,
        } = &mut self.phase
        else {
            unreachable!("tick_load_picker runs only in the LoadPicker phase");
        };
        let resources = context
            .resources
            .menu
            .as_ref()
            .expect("terminal load-picker resources disappeared");
        let cursor = default_modal_cursor(
            &mut context.presentation.sprites.cursor_renderer,
            &mut context.resources.cursor,
            &context.presentation.renderer,
        );
        let outcome = picker.tick(
            &mut ModalScreenIo {
                window: context.window,
                renderer: &mut context.presentation.renderer,
                resources,
                cursor: Some(&cursor),
            },
            &mut context.callbacks.save_manager,
            None,
            crate::ingame_menu::widget_bridge::ScreenAudio {
                sound: Some(&mut context.host.audio.sound),
                backend: context
                    .audio
                    .backend
                    .as_mut()
                    .map(|backend| backend as &mut dyn crate::sound::AudioBackend),
                sample_loader: Some(&context.audio.sample_loader),
            },
        );
        let Some(outcome) = outcome else {
            return TerminalDebriefingProgress::Pending;
        };
        picker.close(&mut context.presentation.renderer);
        match outcome {
            SaveLoadOutcome::Cancel => {
                self.phase =
                    load_picker_cancelled_phase(&self.page, resources, body.clone(), *was_on_stat);
                TerminalDebriefingProgress::Pending
            }
            SaveLoadOutcome::Slot(slot) => {
                let slot = u32::try_from(slot).expect("save catalog exceeds wire slot range");
                self.local_load = match TerminalLoadSelection::capture(
                    &context.callbacks.save_manager,
                    slot,
                ) {
                    Ok(selection) => Some(selection),
                    Err(error) => {
                        tracing::error!(%error, "debriefing selection was removed before acceptance");
                        self.phase = Self::debriefing_phase(&self.page, resources);
                        return TerminalDebriefingProgress::Pending;
                    }
                };
                let result = engine_player_command::DialogResult::Load { slot };
                if let Some(result) = Self::publish_or_accept_local(
                    context,
                    self.page.kind.clone(),
                    result,
                    &mut self.final_dismissal,
                ) {
                    self.finish_final_decision(context, result)
                } else {
                    self.phase = TerminalDebriefingPhase::AwaitingFinalAuthority;
                    TerminalDebriefingProgress::Pending
                }
            }
        }
    }
}

fn apply_terminal_debriefing_action(
    context: &mut TerminalDebriefingContext<'_>,
    outcome: &SettledDebriefingOutcome,
    mission_id: u32,
    local_load: Option<TerminalLoadSelection>,
) -> bool {
    match terminal_debriefing_action(outcome, mission_id) {
        TerminalDebriefingAction::Continue => false,
        TerminalDebriefingAction::LoadRestart => {
            // A multiplayer client never owns a local restart save: the
            // host's committed snapshot transition is the restart. The
            // snapshot-wait phase above keeps clients out of this arm;
            // guard here so no path can queue the doomed local load
            // (which fails the executor's host-seat check and can leak
            // into the next mission).
            if !context.playing_back
                && context.host.transport.net().is_some()
                && context.host.transport.local_seat() != engine_player_command::PlayerId::HOST
            {
                tracing::error!(
                    "terminal Restart on a multiplayer client sought a local load; \
                     awaiting the host snapshot instead"
                );
                context.game.operation.set(GameCode::LevelInProgress);
                return false;
            }
            context
                .callbacks
                .queue_operation(SaveLoadRequest::LoadRestart);
            context.game.operation.set(GameCode::LevelInProgress);
            false
        }
        TerminalDebriefingAction::Load { slot, mission_id } => {
            // Losing a transport must not turn a former client into local file
            // authority while its host-authored decision is settling.
            let is_client =
                context.host.transport.local_seat() != engine_player_command::PlayerId::HOST;
            let request = match terminal_debriefing_load_request(
                &context.callbacks.save_manager,
                local_load,
                slot,
                mission_id,
                context.playing_back,
                is_client,
            ) {
                Ok(Some(request)) => request,
                Ok(None) => {
                    tracing::debug!(
                        slot,
                        "terminal replay load is owned by recorded restore boundaries"
                    );
                    context.game.operation.set(GameCode::LevelInProgress);
                    return false;
                }
                Err(error) => {
                    tracing::error!("Debriefing load rejected stale slot: {error:#}");
                    return false;
                }
            };
            context.callbacks.queue_operation(request);
            context.game.operation.set(GameCode::LevelInProgress);
            false
        }
        TerminalDebriefingAction::EmergencyExit => true,
    }
}

fn settle_terminal_debriefing(
    context: &mut TerminalDebriefingContext<'_>,
    pending: PendingTerminalDebriefing,
) -> TerminalDebriefingProgress {
    let PendingTerminalDebriefing {
        exit_code,
        terminal_mission_id,
        ..
    } = pending;
    let mut campaign = context.manager.engine.export_coop_campaign();
    if exit_code == GameCode::LevelSucceeded {
        let run_context = context
            .host
            .session_achievement_eligibility()
            .unwrap_or_else(|error| panic!("achievement history promotion failed: {error}"))
            .promotion_context(context.host.transport.net().is_some());
        if let Some((key, policy, facts)) = context
            .manager
            .engine
            .mission_achievement_attestation_facts(run_context, &context.assets.profile_manager)
        {
            // The attestation mutates hashed EngineInner state. Stage it as a
            // deterministic command so every seat (and every rollback) applies
            // exactly the same facts; never mutate the engine out of band.
            super::dispatch::dispatch_local_command(
                &context.host.transport,
                &mut context.frame.stage_post_commands(),
                &robin_engine::player_command::PlayerCommand::AttestMissionAchievementResults {
                    key,
                    policy,
                    context: facts,
                },
            );
            // The profile export is a host-only side effect; attest a copy so
            // the authoritative engine stays untouched until the command runs.
            if let Err(error) = campaign.attest_mission_achievement_attempt(
                key,
                policy,
                facts,
                &context.assets.profile_manager,
            ) {
                tracing::warn!(%error, "profile campaign attestation refused");
            }
        }
    }

    // The deterministic terminal command has now appended the raw attempt.
    // Promote that exact post-command campaign, never the pre-terminal clone.
    crate::main_entry::RustCallbacks::promote_terminal_profile(
        context.host.application_context(),
        &campaign,
        &context.assets.profile_manager,
    );

    // This cooperative flow bypasses the synchronous Game terminal handlers
    // that supplied the win/loss jingle in the original main loop.
    if matches!(exit_code, GameCode::LevelSucceeded | GameCode::LevelFailed)
        && let Some(backend) = context.audio.backend.as_mut()
    {
        let jingle = if exit_code == GameCode::LevelSucceeded {
            crate::sound::Jingle::MissionWon
        } else {
            crate::sound::Jingle::MissionLost
        };
        context.host.audio.sound.play_jingle(jingle, backend);
    }

    let Some(end) = crate::ingame_menu::MissionEndKind::from_exit_code(exit_code) else {
        return TerminalDebriefingProgress::Complete;
    };
    if context.resources.menu.is_none() {
        tracing::warn!("terminal debriefing resources unavailable — skipping modal sequence");
        return TerminalDebriefingProgress::Complete;
    }

    let outcome = leaderboard_outcome(exit_code).unwrap_or_else(|| {
        panic!("terminal debriefing received non-attempt operation {exit_code:?}")
    });
    let leaderboard = context
        .leaderboard
        .as_mut()
        .unwrap_or_else(|| panic!("interactive mission has no leaderboard runtime"));
    // A terminal debriefing owns one leaderboard preparation. When a restart
    // snapshot is dropped mid-transition the same runtime can settle a second
    // debriefing, so re-arm the exhausted preparation before capturing it.
    leaderboard.rearm_for_new_attempt();
    let leaderboard_preparation = leaderboard
        .capture_terminal(
            outcome,
            context.host.transport.local_seat(),
            context
                .assets
                .profile_manager
                .missions
                .iter()
                .find(|mission| mission.id == terminal_mission_id)
                .expect("completed mission retains its profile"),
            context.manager.engine.sim_config(),
        )
        .unwrap_or_else(|error| panic!("mission-end leaderboard capture failed: {error}"));
    let page = terminal_debriefing_page(context, end, terminal_mission_id);
    let state = TerminalDebriefingState::new(context, exit_code, page, leaderboard_preparation);
    context.ui.terminal_debriefing = Some(state);
    TerminalDebriefingProgress::Pending
}

/// Advance the terminal mission-state/debrief/load sequence by one outer frame.
/// Drive the mission-end narrative for one frame.
///
/// The page a peer is presenting is also what `/state` reports, because the
/// only description of the screen that cannot drift is the decision order the
/// terminal flow itself validates commands against. A harness (or an agent)
/// reading `/state` therefore learns which dismissal to send without guessing
/// the debriefing's text index.
pub(super) fn drive_tick_exit_modals(
    mut context: TerminalDebriefingContext<'_>,
) -> TerminalDebriefingProgress {
    let progress = drive_tick_exit_modals_inner(&mut context);
    let presentation = if progress == TerminalDebriefingProgress::Pending {
        context
            .ui
            .terminal_debriefing
            .as_ref()
            .and_then(TerminalDebriefingState::presentation)
    } else {
        None
    };
    crate::observability::publish_presentation(presentation);
    progress
}

fn drive_tick_exit_modals_inner(
    context: &mut TerminalDebriefingContext<'_>,
) -> TerminalDebriefingProgress {
    if context.playing_back {
        // Terminal records already carry ApplyQuitMissionUpdates. Reopening
        // live debriefing here would retain a stale modal across the next load
        // and try to promote the campaign or submit another run.
        if let Some(outcome) = context.tick_exit_code {
            super::session_policy::validate_replay_terminal(outcome, context.frame.post_commands())
                .expect("invalid replay terminal");
            context.game.operation.set(GameCode::LevelInProgress);
        }
        return TerminalDebriefingProgress::Inactive;
    }
    if let Some(mut state) = context.ui.terminal_debriefing.take() {
        let progress = state.tick(context);
        if progress == TerminalDebriefingProgress::Pending {
            context.ui.terminal_debriefing = Some(state);
        }
        return progress;
    }

    if let Some(pending) = context.ui.pending_terminal_debriefing.take() {
        let campaign = context.manager.engine.campaign();
        if !terminal_campaign_update_applied(
            campaign.mission_attempt_sequence,
            pending.previous_attempt_sequence(),
        ) && !terminal_update_already_in_state(campaign, pending.previous_attempt_sequence())
        {
            context.ui.pending_terminal_debriefing = Some(pending);
            return TerminalDebriefingProgress::Pending;
        }
        tracing::info!(
            exit_code = ?pending.exit_code,
            attempt_sequence = context.manager.engine.campaign().mission_attempt_sequence,
            "mission completion update applied; opening debriefing"
        );
        return settle_terminal_debriefing(context, pending);
    }

    let Some(exit_code) = context.tick_exit_code else {
        return TerminalDebriefingProgress::Inactive;
    };
    super::session_policy::TerminalAdapter::Interactive
        .admit_campaign_transition()
        .expect("interactive terminal adapter owns campaign transition services");
    tracing::info!("Engine tick returned: {:?}", exit_code);
    // A history replay restores campaign progression while applying terminal
    // updates. Freeze the loaded mission identity first so the debriefing and
    // load/restart actions continue to refer to the mission just played.
    let terminal_mission_id = current_mission_id(
        context.manager.engine.campaign(),
        &context.assets.profile_manager,
    );
    // Campaign/stat updates precede both terminal graphical surfaces. Playback
    // consumes the recorded update instead of generating a second local one.
    let previous_attempt_sequence = stage_terminal_campaign_update(
        context.playing_back,
        &context.host.transport,
        context.frame,
        exit_code,
        context.manager.engine.sim_config().difficulty,
        context.manager.engine.campaign().mission_attempt_sequence,
    );
    tracing::info!(
        ?exit_code,
        local_seat = ?context.host.transport.local_seat(),
        previous_attempt_sequence,
        "waiting for authoritative mission completion update"
    );
    context.ui.pending_terminal_debriefing = Some(PendingTerminalDebriefing {
        exit_code,
        terminal_mission_id,
        previous_attempt_sequence,
    });
    // Hold the operation in progress while the deterministic terminal command
    // is applied and the frame-driven debrief/leaderboard sequence settles.
    context.game.operation.set(GameCode::LevelInProgress);
    TerminalDebriefingProgress::Pending
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_state() -> TerminalDebriefingState {
        use robin_engine::player_command::{DebriefingTextId, ModalKind};
        let text_id = DebriefingTextId::from_outcome(true, 0);
        TerminalDebriefingState {
            decisions: super::super::session_policy::TerminalDecisionOrder::new(text_id),
            final_dismissal: ModalDismissalGate::default(),
            exit_code: GameCode::LevelSucceeded,
            page: TerminalDebriefingPage {
                kind: ModalKind::FinalDebriefing { text_id },
                body: String::new(),
                mission_length: 0,
                quick_load_key: None,
                restart_allowed: false,
                restart_snapshot_exists: false,
                mission_id: 1,
                end: crate::ingame_menu::MissionEndKind::Won,
                mission_stat: Default::default(),
            },
            phase: TerminalDebriefingPhase::AwaitingFinalAuthority,
            snapshot_wait_since: None,
            snapshot_confirm_budget: snapshot_confirm_budget(0),
            leaderboard_preparation: None,
            local_load: None,
            http_result: None,
        }
    }

    fn selected_catalog(root: &std::path::Path) -> crate::savegame::SaveGameManager {
        use crate::savegame::{SaveGame, SaveGameManager, SlotState};
        let mut manager = SaveGameManager::new(root.to_string_lossy().into_owned());
        let mut selected = SaveGame::new("Selected".into(), "Selected".into(), 1);
        selected.timestamp = "20".into();
        manager.insert_test_slot(selected, SlotState::Draft);
        manager
    }

    fn reorder_catalog(manager: &mut crate::savegame::SaveGameManager) {
        use crate::savegame::{SaveGame, SlotState};
        let mut autosave = SaveGame::new("Autosave_1_0000".into(), "Earlier".into(), 1);
        autosave.timestamp = "10".into();
        manager.insert_test_slot(autosave, SlotState::Draft);
        manager.sort_by_time();
        assert_eq!(manager.slot_name(0).unwrap().as_str(), "Autosave_1_0000");
    }

    #[test]
    fn terminal_http_rejects_unbound_selection_without_retaining_a_decision() {
        use robin_engine::player_command::DialogResult;
        let root = tempfile::tempdir().unwrap();
        let manager = selected_catalog(root.path());
        let mut state = terminal_state();
        for (slot, catalog) in [(0, None), (99, Some(&manager))] {
            assert!(
                state
                    .queue_http_result(
                        state.page.kind.clone(),
                        DialogResult::Load { slot },
                        catalog
                    )
                    .is_err()
            );
            assert!(state.http_result.is_none());
            assert!(state.local_load.is_none());
            assert!(!state.final_dismissal.is_pending());
        }
    }

    #[test]
    fn terminal_http_selection_is_pinned_before_authority_and_leaderboard_waits() {
        use robin_engine::player_command::DialogResult;
        let root = tempfile::tempdir().unwrap();
        let mut manager = selected_catalog(root.path());
        let mut state = terminal_state();
        state
            .queue_http_result(
                state.page.kind.clone(),
                DialogResult::Load { slot: 0 },
                Some(&manager),
            )
            .unwrap();
        reorder_catalog(&mut manager);
        // Both waits preserve the same local capability, independent of the
        // numeric result echoed by authority and retained for the replay.
        state.phase = TerminalDebriefingPhase::AwaitingFinalAuthority;
        let (_, decision) = state.http_result.take().unwrap();
        state.phase = TerminalDebriefingPhase::AwaitingLeaderboard {
            outcome: final_debriefing_outcome_from_replay(decision),
        };
        let target =
            terminal_load_target(&manager, state.local_load.take(), 0, false, false).unwrap();
        let TerminalLoadTarget::Local(handle) = target else {
            panic!("local selection lost")
        };
        assert_eq!(handle.name().as_str(), "Selected");
        assert_eq!(manager.resolve_handle(&handle).unwrap(), 1);
    }

    #[test]
    fn terminal_picker_selection_survives_reordering_but_rejects_retirement() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = selected_catalog(root.path());
        let selected = TerminalLoadSelection::capture(&manager, 0).unwrap();
        reorder_catalog(&mut manager);
        manager.remove(1).unwrap();
        assert!(selected.resolve(&manager, 0).is_err());

        // Reusing the exact basename must not revive the selected generation.
        manager.insert_test_slot(
            crate::savegame::SaveGame::new("Selected".into(), "Replacement".into(), 1),
            crate::savegame::SlotState::Draft,
        );
        let selected = TerminalLoadSelection::capture(&manager, 1).unwrap();
        manager.remove(1).unwrap();
        manager.insert_test_slot(
            crate::savegame::SaveGame::new("Selected".into(), "Replacement again".into(), 1),
            crate::savegame::SlotState::Draft,
        );
        assert!(selected.resolve(&manager, 1).is_err());
    }

    #[test]
    fn terminal_remote_and_replay_indices_never_authorize_local_files() {
        let root = tempfile::tempdir().unwrap();
        let manager = selected_catalog(root.path());
        let other = selected_catalog(root.path());
        assert!(
            TerminalLoadSelection::capture(&manager, 0)
                .unwrap()
                .resolve(&other, 0)
                .is_err()
        );
        assert!(
            TerminalLoadSelection::capture(&manager, 0)
                .unwrap()
                .resolve(&manager, 1)
                .is_err()
        );
        assert!(terminal_load_target(&manager, None, 0, false, false).is_err());
        for (playback, client) in [(true, false), (false, true)] {
            // Even a client that proposed this number locally must await the
            // host payload rather than selecting its own same-numbered save.
            let local = TerminalLoadSelection::capture(&manager, 0).unwrap();
            let target = terminal_load_target(&other, Some(local), 0, playback, client).unwrap();
            assert!(match target {
                TerminalLoadTarget::ReplayContinuation => playback,
                TerminalLoadTarget::AuthoritativeSnapshot => client && !playback,
                TerminalLoadTarget::Local(_) => false,
            });
        }
    }

    /// The debriefing's `Load` action must hand the session the exact slot the
    /// picker pinned, together with the campaign position (mission id) the
    /// request was produced for. A cross-mission payload uses that id to route
    /// through the session reload boundary, so dropping it leaves the player
    /// in the mission that just ended instead of the save's position.
    #[test]
    fn debriefing_load_restores_campaign_position() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = selected_catalog(root.path());
        let mission_id = 17;
        let selection = TerminalLoadSelection::capture(&manager, 0).unwrap();
        let request = terminal_debriefing_load_request(
            &manager,
            Some(selection),
            0,
            mission_id,
            false,
            false,
        )
        .unwrap()
        .expect("a locally accepted load must queue a request");
        let SaveLoadRequest::Load {
            slot: Some(handle),
            mission_id: carried,
        } = request
        else {
            panic!("debriefing load must queue a Load request")
        };
        assert_eq!(handle.name().as_str(), "Selected");
        assert_eq!(manager.resolve_handle(&handle).unwrap(), 0);
        assert_eq!(
            carried, mission_id,
            "the campaign position must travel with the request"
        );

        // Reordering the catalogue after the picker accepted the slot cannot
        // redirect the load to a different campaign position: the pinned
        // selection still names "Selected", now at catalogue index 1.
        let selection = TerminalLoadSelection::capture(&manager, 0).unwrap();
        reorder_catalog(&mut manager);
        let request = terminal_debriefing_load_request(
            &manager,
            Some(selection),
            0,
            mission_id,
            false,
            false,
        )
        .unwrap()
        .unwrap();
        let SaveLoadRequest::Load {
            slot: Some(handle), ..
        } = request
        else {
            panic!("debriefing load must queue a Load request")
        };
        assert_eq!(handle.name().as_str(), "Selected");
        assert_eq!(manager.resolve_handle(&handle).unwrap(), 1);

        // Without local selection authority no request is produced; a recorded
        // load owns its restore boundary and queues nothing here.
        assert!(
            terminal_debriefing_load_request(&manager, None, 1, mission_id, false, false).is_err()
        );
        assert!(
            terminal_debriefing_load_request(&manager, None, 1, mission_id, true, false)
                .unwrap()
                .is_none()
        );
    }

    /// Cancelling the load picker rebuilds the debriefing page with the same
    /// body and the same stat/body position the player left, instead of
    /// dropping back to the first line or abandoning the page.
    #[test]
    fn load_picker_cancel_returns_to_debriefing() {
        use crate::ingame_menu::DebriefingContent;
        let state = terminal_state();
        for was_on_stat in [false, true] {
            let content = load_picker_cancel_content(
                &state.page,
                "the complete debriefing body".into(),
                was_on_stat,
            );
            let DebriefingContent {
                body,
                stat,
                mission_length_seconds,
                end,
                restart_allowed,
                quick_load_key,
                restart_snapshot_exists,
                start_at_stat,
            } = content;
            assert_eq!(body, "the complete debriefing body");
            assert!(stat.is_some());
            assert_eq!(start_at_stat, was_on_stat);
            assert_eq!(mission_length_seconds, state.page.mission_length);
            assert_eq!(end, state.page.end);
            assert_eq!(restart_allowed, state.page.restart_allowed);
            assert_eq!(quick_load_key, state.page.quick_load_key);
            assert_eq!(restart_snapshot_exists, state.page.restart_snapshot_exists);
        }

        let resources = crate::ingame_menu::IngameMenuResources::stub();
        let phase = load_picker_cancelled_phase(
            &state.page,
            &resources,
            "the complete debriefing body".into(),
            true,
        );
        assert!(
            matches!(phase, TerminalDebriefingPhase::Debriefing(_)),
            "a cancelled picker re-enters the debriefing page"
        );
    }

    #[test]
    fn client_terminal_load_keeps_simulation_paused_before_snapshot_prepare_arrives() {
        use robin_engine::player_command::PlayerId;
        let mut state = terminal_state();
        let outcome = SettledDebriefingOutcome::Load { slot: 7 };
        state.phase = TerminalDebriefingPhase::AwaitingLeaderboard {
            outcome: SettledDebriefingOutcome::Load { slot: 7 },
        };
        assert!(state.await_remote_snapshot(&outcome, false, PlayerId(1)));
        assert!(matches!(
            state.phase,
            TerminalDebriefingPhase::AwaitingSnapshot
        ));
        let mut ui = MissionUi::new(false);
        ui.terminal_debriefing = Some(state);
        // There is deliberately no transport prepare/reconnecting flag yet.
        // The terminal owner stops gameplay, but the network clock must keep
        // carrying the host's delayed campaign and restart commands.
        assert!(ui.terminal_flow_active());
        assert!(!ui.terminal_pauses_timeline(true));
        assert!(ui.terminal_pauses_timeline(false));
        assert!(!Game::default().should_run_hourglass(false, false, ui.terminal_flow_active()));
        assert!(
            ui.terminal_debriefing
                .as_ref()
                .unwrap()
                .http_result
                .is_none()
        );
    }

    /// `/state` must name the page the peer validates commands against, or a
    /// client cannot send the dismissal it is looking at: the debriefing kind
    /// carries the mission script's text index, which nobody else can guess.
    #[test]
    fn the_presentation_is_the_decision_order_the_flow_validates() {
        let mut state = terminal_state();
        let kind = state.current_kind().expect("a page is current");
        let presentation = state.presentation().expect("a debriefing is on screen");
        assert_eq!(
            presentation["kind"],
            serde_json::to_value(&kind).expect("a modal kind serializes")
        );
        assert_eq!(
            presentation["results"],
            serde_json::json!(["Completed", "Restart", "Aborted", "Load"])
        );

        state
            .decisions
            .accept(&kind)
            .expect("the page accepts its own kind");
        assert!(
            state.presentation().is_none(),
            "a settled page presents nothing"
        );
    }

    #[test]
    fn client_terminal_completion_waits_for_the_host_snapshot() {
        use robin_engine::player_command::PlayerId;
        let mut state = terminal_state();
        assert!(!state.awaiting_snapshot());
        assert!(state.await_remote_snapshot(&SettledDebriefingOutcome::Ok, false, PlayerId(1)));
        assert!(state.awaiting_snapshot());
        for (replay, seat) in [(true, PlayerId(1)), (false, PlayerId::HOST)] {
            let mut state = terminal_state();
            assert!(!state.await_remote_snapshot(&SettledDebriefingOutcome::Ok, replay, seat));
        }
    }

    #[test]
    fn terminal_restart_on_client_awaits_snapshot_and_queues_no_local_load() {
        use robin_engine::player_command::PlayerId;
        // Driving `finish_leaderboard` is the phase-machine observation
        // `tick` consumes: `WaitForSnapshot` is the arm that returns
        // `Pending` without ever reaching
        // `apply_terminal_debriefing_action`, so no
        // `SaveLoadRequest::LoadRestart` is queued on the callbacks.
        // The host's committed transition is then applied by the
        // normal outer-loop gate, exactly as for Load/Ok above.
        let mut state = terminal_state();
        state.phase = TerminalDebriefingPhase::AwaitingLeaderboard {
            outcome: SettledDebriefingOutcome::Restart,
        };
        assert!(matches!(
            state.finish_leaderboard(false, false, PlayerId(1), true),
            LeaderboardCompletionStep::WaitForSnapshot
        ));
        assert!(state.awaiting_snapshot());
        // The host still derives its local restart load, and recorded
        // playback still follows its recorded restore boundary.
        for (playing_back, seat) in [(true, PlayerId(1)), (false, PlayerId::HOST)] {
            let mut state = terminal_state();
            assert!(!state.await_remote_snapshot(
                &SettledDebriefingOutcome::Restart,
                playing_back,
                seat
            ));
            assert!(!state.awaiting_snapshot());
        }
    }

    /// The wait for the confirmation commit is bounded: the authority that could
    /// confirm it may never answer, and a screen that waits forever is the hang
    /// the audit ranked first.
    #[test]
    fn an_unconfirmed_snapshot_wait_gives_up_when_its_budget_ends() {
        use robin_engine::player_command::PlayerId;
        let mut state = terminal_state();
        assert!(!state.awaiting_snapshot());
        assert!(state.await_remote_snapshot(&SettledDebriefingOutcome::Ok, false, PlayerId(1)));
        assert!(state.awaiting_snapshot());

        let start = std::time::Instant::now();
        let budget = state.snapshot_confirm_budget;
        assert!(!state.snapshot_wait_expired(start));
        assert!(!state.snapshot_wait_expired(start + budget / 2));
        assert!(state.snapshot_wait_expired(start + budget));
    }

    /// A client must not give up before the authority's own commit deadline:
    /// the old fixed 30 s wait was shorter than the host's >= 60 s budget, so a
    /// legitimate commit could arrive after the client had already ejected.
    #[test]
    fn client_snapshot_wait_budget_covers_host_transition_budget() {
        let host_floor = robin_engine::multiplayer::transition_budget(0);
        let client_budget = snapshot_confirm_budget(0);
        assert!(
            client_budget >= host_floor,
            "client wait {client_budget:?} is shorter than the host's floor {host_floor:?}"
        );
        // The host may prepare a larger payload; its own wait must cover that
        // budget too, not just the client's floor.
        let large_payload_bytes = 8 * 1024 * 1024;
        assert!(
            snapshot_confirm_budget(large_payload_bytes)
                >= robin_engine::multiplayer::transition_budget(large_payload_bytes)
        );
    }

    #[test]
    fn recorded_terminal_load_does_not_wait_for_a_live_snapshot() {
        use robin_engine::player_command::PlayerId;
        let outcome = SettledDebriefingOutcome::Load { slot: 7 };
        for seat in [PlayerId::HOST, PlayerId(1)] {
            let mut state = terminal_state();
            assert!(!state.await_remote_snapshot(&outcome, true, seat));
            assert!(!matches!(
                state.phase,
                TerminalDebriefingPhase::AwaitingSnapshot
            ));
        }
        let mut state = terminal_state();
        assert!(!state.await_remote_snapshot(&outcome, false, PlayerId::HOST));
    }

    #[test]
    fn terminal_http_cannot_replace_a_retained_failed_decision() {
        use robin_engine::multiplayer::{MultiplayerSessionId, NetChannels};
        use robin_engine::player_command::DialogResult;
        let mut state = terminal_state();
        let kind = state.page.kind.clone();
        state
            .queue_http_result(kind.clone(), DialogResult::Aborted, None)
            .unwrap();
        assert!(
            state
                .queue_http_result(kind.clone(), DialogResult::Completed, None)
                .is_err()
        );
        assert_eq!(
            state.http_result.take(),
            Some((kind.clone(), DialogResult::Aborted))
        );

        let (net, _incoming, outgoing, _, _) = NetChannels::new();
        net.install_session_id(MultiplayerSessionId([9; 32]))
            .unwrap();
        drop(outgoing);
        let modal = crate::ingame_menu::ModalNet::new(&net, kind.clone(), true);
        let gate = &mut state.final_dismissal;
        let result = DialogResult::Load { slot: 7 };
        assert_eq!(gate.request(result, Some(&modal)), None);
        assert_eq!(gate.poll(Some(&modal)), None);
        assert!(
            state
                .queue_http_result(kind.clone(), DialogResult::Completed, None)
                .is_err()
        );
        assert!(state.http_result.is_none());
        assert_eq!(
            state.current_kind(),
            Some(kind.clone()),
            "failed publication cannot advance terminal decision order"
        );
        let (replacement, _incoming, outgoing, _, _) = NetChannels::new();
        replacement
            .install_session_id(MultiplayerSessionId([9; 32]))
            .unwrap();
        let replacement = crate::ingame_menu::ModalNet::new(&replacement, kind.clone(), true);
        let gate = &mut state.final_dismissal;
        assert_eq!(gate.poll(Some(&replacement)), Some(result));
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            robin_engine::multiplayer::NetOutbound::ModalDecision(
                robin_engine::multiplayer::ModalDecision {
                    result: observed,
                    ..
                }
            ) if observed == result
        ));
        state.decisions.accept(&kind).unwrap();
        assert_eq!(state.current_kind(), None);
    }

    #[test]
    fn playback_terminal_keeps_recorded_update_and_debrief_progression() {
        let host = Host::scratch(800.0, 600.0);
        let command = PlayerCommand::ApplyQuitMissionUpdates {
            exit_code: GameCode::LevelFailed,
            difficulty: Default::default(),
            completed_at_unix_seconds: Some(123),
            campaign_run_nonce: Some(456),
        };
        for pre_command in [false, true] {
            let mut frame = MissionFrame::new(0);
            if pre_command {
                frame.stage_commands().push(command.clone());
            } else {
                frame.stage_post_commands().push(command.clone());
            }
            let before = (
                bitcode::encode(frame.commands()),
                bitcode::encode(frame.post_commands()),
            );
            let current = if pre_command { 42 } else { 41 };
            let previous = stage_terminal_campaign_update(
                true,
                &host.transport,
                &mut frame,
                GameCode::LevelFailed,
                Default::default(),
                current,
            );
            assert_eq!(previous, 41);
            assert_eq!(
                (
                    bitcode::encode(frame.commands()),
                    bitcode::encode(frame.post_commands())
                ),
                before,
                "playback must retain exactly the recorded command, timestamp and nonce"
            );
            assert_eq!(
                terminal_campaign_update_applied(current, previous),
                pre_command
            );
            assert!(terminal_campaign_update_applied(42, previous));
        }
        let mut frame = MissionFrame::new(0);
        let previous = stage_terminal_campaign_update(
            true,
            &host.transport,
            &mut frame,
            GameCode::LevelFailed,
            Default::default(),
            41,
        );
        assert!(
            frame.post_commands().is_empty(),
            "await a later recorded multiplayer echo"
        );
        assert!(!terminal_campaign_update_applied(41, previous));
        assert!(terminal_campaign_update_applied(42, previous));
    }

    #[test]
    fn live_terminal_still_stages_one_campaign_update() {
        let host = Host::scratch(800.0, 600.0);
        let mut frame = MissionFrame::new(0);
        let previous = stage_terminal_campaign_update(
            false,
            &host.transport,
            &mut frame,
            GameCode::LevelFailed,
            Default::default(),
            41,
        );
        assert_eq!(previous, 41);
        assert_eq!(frame.post_commands().len(), 1);
        assert!(matches!(
            frame.post_commands()[0].command,
            PlayerCommand::ApplyQuitMissionUpdates {
                exit_code: GameCode::LevelFailed,
                ..
            }
        ));
    }

    #[test]
    fn host_completion_echo_releases_debriefing_without_running_gameplay() {
        use crate::multiplayer::{NetChannels, NetOutbound};
        use robin_engine::engine::{Engine, LevelAssets, SimulationFrameInput};
        use robin_engine::player_command::PlayerId;
        let mut assets = LevelAssets::new();
        std::sync::Arc::make_mut(&mut assets.profile_manager)
            .missions
            .push(robin_engine::profiles::MissionProfile::default());
        let mut campaign = robin_engine::campaign::Campaign::default();
        campaign.missions.push(robin_engine::mission::Mission {
            profile_idx: Some(0),
            ..Default::default()
        });
        campaign.current_mission_idx = Some(0);
        let mut engine = Engine::new_for_test(800.0, 600.0, campaign, &mut assets).unwrap();
        let (net, _incoming, outgoing, _, _) = NetChannels::new();
        let transport = crate::host::HostTransport::test_session(net, PlayerId::HOST);
        let mut frame = MissionFrame::new(10);
        let previous = stage_terminal_campaign_update(
            false,
            &transport,
            &mut frame,
            GameCode::LevelSucceeded,
            Default::default(),
            engine.campaign().mission_attempt_sequence,
        );
        assert!(frame.post_commands().is_empty());
        assert!(!terminal_campaign_update_applied(
            engine.campaign().mission_attempt_sequence,
            previous
        ));
        let NetOutbound::Input { command, .. } = outgoing.try_recv().unwrap() else {
            panic!("host must publish its completion command");
        };
        let tick = engine.simulation_tick();
        engine
            .advance_frame(
                &assets,
                SimulationFrameInput::new(vec![command.into()]).with_hourglass(false),
            )
            .unwrap();
        assert_eq!(engine.simulation_tick(), tick);
        assert!(terminal_campaign_update_applied(
            engine.campaign().mission_attempt_sequence,
            previous
        ));
        assert!(outgoing.try_recv().is_err());
    }

    #[test]
    fn client_terminal_waits_for_host_update_without_sending_a_forbidden_command() {
        use crate::multiplayer::NetChannels;
        use robin_engine::player_command::PlayerId;
        let mut host = Host::scratch(800.0, 600.0);
        let (net, _incoming, outgoing, _, _) = NetChannels::new();
        host.transport.install_session(
            net,
            PlayerId(1),
            "Test".into(),
            0,
            Default::default(),
            None,
        );
        let mut frame = MissionFrame::new(10);
        let previous = stage_terminal_campaign_update(
            false,
            &host.transport,
            &mut frame,
            GameCode::LevelFailed,
            Default::default(),
            41,
        );
        assert_eq!(previous, 41);
        assert!(frame.post_commands().is_empty());
        assert!(outgoing.try_recv().is_err());
        assert!(!terminal_campaign_update_applied(41, previous));
        assert!(terminal_campaign_update_applied(42, previous));
    }

    #[test]
    fn a_reconnecting_peer_whose_snapshot_already_carried_the_terminal_update_can_open_its_page() {
        use robin_engine::campaign::Campaign;
        use robin_engine::campaign_history::MissionAttemptOutcome;
        use robin_engine::mission::Mission;
        let mut campaign = Campaign::default();
        campaign.missions.push(Mission::new());
        campaign.current_mission_idx = Some(0);
        // The host's terminal update was applied before the snapshot this peer
        // adopted: the sequence and the recorded attempt both name attempt 1.
        campaign.record_mission_attempt(
            0,
            MissionAttemptOutcome::Lost,
            Some(100),
            Some(1),
            60,
            Default::default(),
            &Default::default(),
            None,
        );
        assert_eq!(campaign.mission_attempt_sequence, 1);
        assert!(terminal_update_already_in_state(&campaign, 1));
        assert!(!terminal_campaign_update_applied(
            campaign.mission_attempt_sequence,
            1
        ));

        // A live peer still waits for the command that advances the sequence.
        let mut live = Campaign::default();
        live.missions.push(Mission::new());
        live.current_mission_idx = Some(0);
        assert!(!terminal_update_already_in_state(&live, 0));
    }

    #[test]
    fn mission_completion_clock_returns_consistent_epoch_units() {
        let (seconds, nanos) = mission_completion_clock();
        let seconds = seconds.expect("current clock must be representable as Unix seconds");
        let nanos = nanos.expect("current clock must be representable as Unix nanoseconds");
        assert!(seconds > 0);
        assert_eq!(nanos / 1_000_000_000, seconds as u64);
    }

    #[test]
    fn terminal_debriefing_maps_to_explicit_control_actions() {
        let mission_id = 42;
        let cases = [
            (
                SettledDebriefingOutcome::Ok,
                TerminalDebriefingAction::Continue,
            ),
            (
                SettledDebriefingOutcome::Restart,
                TerminalDebriefingAction::LoadRestart,
            ),
            (
                SettledDebriefingOutcome::Load { slot: 7 },
                TerminalDebriefingAction::Load {
                    slot: 7,
                    mission_id,
                },
            ),
            (
                SettledDebriefingOutcome::EmergencyEnd,
                TerminalDebriefingAction::EmergencyExit,
            ),
        ];
        for (outcome, expected) in cases {
            assert_eq!(terminal_debriefing_action(&outcome, mission_id), expected);
        }
    }

    #[test]
    fn terminal_text_table_follows_win_loss_outcome() {
        use crate::ingame_menu::MissionEndKind;
        assert_eq!(debriefing_text_table_id(MissionEndKind::Won, 100, 200), 100);
        assert_eq!(
            debriefing_text_table_id(MissionEndKind::Lost, 100, 200),
            200
        );
        // An abandoned mission reads the lose table: the script's
        // `ChooseVictoryDefeatText` picks the retreat entry there.
        assert_eq!(
            debriefing_text_table_id(MissionEndKind::Aborted, 100, 200),
            200
        );
    }

    #[test]
    fn aborted_page_dismissal_returns_to_the_campaign() {
        use crate::ingame_menu::MissionEndKind;
        use robin_engine::player_command::{DebriefingTextId, DialogResult, ModalKind};

        // The abandon command ends the level as `LevelInterrupted`, which is
        // its own page. Missions that define an abandoned variant select the
        // lose table's retreat entry from `Finalize(abandoned=1)`.
        let end = MissionEndKind::from_exit_code(GameCode::LevelInterrupted).unwrap();
        assert_eq!(end, MissionEndKind::Aborted);
        assert_eq!(debriefing_text_table_id(end, 100, 200), 200);
        let text_id = DebriefingTextId::from_outcome(end.is_won(), 1);

        let mut decisions = super::super::session_policy::TerminalDecisionOrder::new(text_id);
        let page = decisions.current_kind().unwrap();
        assert_eq!(page, ModalKind::FinalDebriefing { text_id });
        decisions.accept(&page).expect("debriefing page dismissal");
        assert_eq!(decisions.current_kind(), None);

        // Dismissing the aborted page settles on Continue: the session loop
        // keeps the `LevelInterrupted` outcome and reopens the campaign map.
        let settled = final_debriefing_outcome_from_replay(DialogResult::Completed);
        assert_eq!(
            terminal_debriefing_action(&settled, 7),
            TerminalDebriefingAction::Continue
        );
    }

    #[test]
    fn leaderboard_outcome_is_defined_only_for_terminal_attempts() {
        assert_eq!(
            leaderboard_outcome(GameCode::LevelSucceeded),
            Some(crate::leaderboard_mission_end::MissionEndOutcome::Won)
        );
        assert_eq!(
            leaderboard_outcome(GameCode::LevelFailed),
            Some(crate::leaderboard_mission_end::MissionEndOutcome::Lost)
        );
        assert_eq!(
            leaderboard_outcome(GameCode::LevelInterrupted),
            Some(crate::leaderboard_mission_end::MissionEndOutcome::Interrupted)
        );
        assert_eq!(leaderboard_outcome(GameCode::LevelInProgress), None);
        assert_eq!(leaderboard_outcome(GameCode::LevelRestart), None);
    }

    #[test]
    fn debriefing_waits_for_the_terminal_campaign_command() {
        assert!(!terminal_campaign_update_applied(41, 41));
        assert!(!terminal_campaign_update_applied(40, 41));
        assert!(terminal_campaign_update_applied(42, 41));
    }

    fn phase_name(phase: &TerminalDebriefingPhase) -> &'static str {
        match phase {
            TerminalDebriefingPhase::Debriefing(_) => "Debriefing",
            TerminalDebriefingPhase::LoadPicker { .. } => "LoadPicker",
            TerminalDebriefingPhase::AwaitingFinalAuthority => "AwaitingFinalAuthority",
            TerminalDebriefingPhase::LeaderboardPendingStart { .. } => "LeaderboardPendingStart",
            TerminalDebriefingPhase::AwaitingLeaderboard { .. } => "AwaitingLeaderboard",
            TerminalDebriefingPhase::AwaitingSnapshot => "AwaitingSnapshot",
        }
    }

    /// The live debriefing's observable phase chain. `tick` feeds the same
    /// three observations to the phase methods this drives (decision,
    /// leaderboard finished, host with net); only the renderer-bound work and
    /// the campaign commit after the snapshot are outside them.
    #[test]
    fn terminal_phase_chain_reaches_awaiting_snapshot() {
        use crate::ingame_menu::{DebriefingContent, DebriefingModalState, IngameMenuResources};
        use robin_engine::player_command::{DialogResult, PlayerId};

        // Board-endpoint stand-in: the real one-shot preparation the runtime
        // hands a terminal debriefing, captured exactly as
        // `settle_terminal_debriefing` captures it. The leaderboard screen
        // itself is owned by the UI task and needs a renderer; its completion
        // is an observation the phase machine consumes, supplied below.
        let mission = robin_engine::profiles::MissionProfile {
            mission_filename: crate::leaderboard::test_fixtures::MISSION_ID.into(),
            ..Default::default()
        };
        let mut runtime = super::super::leaderboard_runtime::MissionLeaderboardRuntime::new();
        let preparation = runtime
            .capture_terminal(
                crate::leaderboard_mission_end::MissionEndOutcome::Won,
                PlayerId::HOST,
                &mission,
                robin_engine::engine::SimConfig::default(),
            )
            .expect("board endpoint preparation");

        let mut state = terminal_state();
        state.exit_code = GameCode::LevelSucceeded;
        state.leaderboard_preparation = Some(preparation);
        let resources = IngameMenuResources::stub();
        state.phase = TerminalDebriefingPhase::Debriefing(DebriefingModalState::new(
            &resources,
            DebriefingContent::default(),
        ));
        let mut observed = vec![phase_name(&state.phase)];

        assert!(
            state
                .settle_final_decision(DialogResult::Completed, true)
                .is_none(),
            "a completed debriefing hands its outcome to the leaderboard"
        );
        observed.push(phase_name(&state.phase));

        let LeaderboardPreparationStep::Started(_board_preparation) =
            state.start_leaderboard(false)
        else {
            panic!("the leaderboard UI task must receive the board preparation")
        };
        observed.push(phase_name(&state.phase));

        let LeaderboardCompletionStep::BeginExit =
            state.finish_leaderboard(false, false, PlayerId::HOST, true)
        else {
            panic!("a won host mission must begin the campaign-exit transition")
        };
        observed.push(phase_name(&state.phase));

        // The commit is outside this phase machine: the outer frame loop
        // consumes it and exits the mission. The host echo that releases the
        // debriefing is bound by
        // `host_completion_echo_releases_debriefing_without_running_gameplay`;
        // stage the same campaign command here to observe that the handoff is
        // live without claiming an unobserved `Complete` phase.
        let host = Host::scratch(800.0, 600.0);
        let mut frame = MissionFrame::new(10);
        stage_terminal_campaign_update(
            false,
            &host.transport,
            &mut frame,
            GameCode::LevelSucceeded,
            Default::default(),
            41,
        );
        assert!(frame.post_commands().iter().any(|input| matches!(
            input.command,
            PlayerCommand::ApplyQuitMissionUpdates {
                exit_code: GameCode::LevelSucceeded,
                ..
            }
        )));
        assert!(state.awaiting_snapshot());
        assert!(state.snapshot_wait_since.is_some());

        assert_eq!(
            observed,
            [
                "Debriefing",
                "LeaderboardPendingStart",
                "AwaitingLeaderboard",
                "AwaitingSnapshot",
            ]
        );
    }

    /// D27 / H45: aborting a co-op campaign mission (`LevelInterrupted`) and
    /// dismissing the debriefing as `Aborted` must prepare and commit a
    /// `CampaignExit` snapshot on the host and wait for that commit on the peer,
    /// returning the party to Sherwood instead of taking the single-player
    /// emergency-end exit.
    #[test]
    fn aborted_campaign_mission_prepares_and_commits_campaign_exit() {
        use crate::host::{HostTransport, PendingSnapshotTransitionPayload};
        use crate::ingame_menu::{DebriefingContent, DebriefingModalState, IngameMenuResources};
        use robin_engine::multiplayer::MultiplayerSessionId;
        use robin_engine::player_command::{DialogResult, PlayerId};

        let mission = robin_engine::profiles::MissionProfile {
            mission_filename: crate::leaderboard::test_fixtures::MISSION_ID.into(),
            ..Default::default()
        };
        let mut runtime = super::super::leaderboard_runtime::MissionLeaderboardRuntime::new();
        let preparation = runtime
            .capture_terminal(
                crate::leaderboard_mission_end::MissionEndOutcome::Interrupted,
                PlayerId::HOST,
                &mission,
                robin_engine::engine::SimConfig::default(),
            )
            .expect("board endpoint preparation");

        let resources = IngameMenuResources::stub();

        // Host abort path: settling the aborted page as `Aborted` enters the
        // leaderboard, begins the `CampaignExit` transition, prepares the
        // snapshot, and holds in `AwaitingSnapshot` until the peer commits.
        let (net, _incoming, _outgoing, _, _) = crate::multiplayer::NetChannels::new();
        net.install_session_id(MultiplayerSessionId([45; 32]))
            .unwrap();
        let mut transport = HostTransport::test_session(net, PlayerId::HOST);
        let mut host_state = terminal_state();
        host_state.exit_code = GameCode::LevelInterrupted;
        host_state.leaderboard_preparation = Some(preparation);
        host_state.phase = TerminalDebriefingPhase::Debriefing(DebriefingModalState::new(
            &resources,
            DebriefingContent::default(),
        ));

        // Client abort path: settling the aborted page as `Aborted` also enters
        // the leaderboard and then holds in `AwaitingSnapshot` for the host's commit.
        let (client_net, _client_incoming, _client_outgoing, _, _) =
            crate::multiplayer::NetChannels::new();
        client_net
            .install_session_id(MultiplayerSessionId([45; 32]))
            .unwrap();
        let client_transport = HostTransport::test_session(client_net, PlayerId(1));
        let mut client_state = terminal_state();
        client_state.exit_code = GameCode::LevelInterrupted;
        client_state.phase = TerminalDebriefingPhase::Debriefing(DebriefingModalState::new(
            &resources,
            DebriefingContent::default(),
        ));

        assert!(
            host_state
                .settle_final_decision(DialogResult::Aborted, true)
                .is_none(),
            "a co-op aborted debriefing must hand its outcome to the leaderboard and campaign-exit snapshot"
        );
        assert!(matches!(
            host_state.phase,
            TerminalDebriefingPhase::LeaderboardPendingStart {
                outcome: SettledDebriefingOutcome::EmergencyEnd
            }
        ));

        let LeaderboardPreparationStep::Started(_) = host_state.start_leaderboard(false) else {
            panic!("host leaderboard UI task must start");
        };
        assert!(matches!(
            host_state.phase,
            TerminalDebriefingPhase::AwaitingLeaderboard {
                outcome: SettledDebriefingOutcome::EmergencyEnd
            }
        ));

        assert!(
            matches!(
                host_state.finish_leaderboard(false, false, PlayerId::HOST, true),
                LeaderboardCompletionStep::BeginExit
            ),
            "an aborted co-op host mission must begin the campaign-exit transition"
        );
        assert!(host_state.awaiting_snapshot());

        assert!(
            client_state
                .settle_final_decision(DialogResult::Aborted, true)
                .is_none(),
            "a co-op aborted client debriefing must hand its outcome to the leaderboard"
        );
        assert!(matches!(
            client_state.phase,
            TerminalDebriefingPhase::LeaderboardPendingStart {
                outcome: SettledDebriefingOutcome::EmergencyEnd
            }
        ));
        client_state.phase = TerminalDebriefingPhase::AwaitingLeaderboard {
            outcome: SettledDebriefingOutcome::EmergencyEnd,
        };
        assert!(
            matches!(
                client_state.finish_leaderboard(false, false, PlayerId(1), true),
                LeaderboardCompletionStep::WaitForSnapshot
            ),
            "an aborted co-op client mission must wait for the host snapshot"
        );
        assert!(client_state.awaiting_snapshot());

        // The snapshot payload prepared by the host for an aborted mission must
        // carry `CampaignExit` with `LevelInterrupted` so `apply_committed_transition`
        // returns the party to Sherwood with `GameCode::LevelInterrupted`.
        let host_engine = robin_engine::test_support::fresh_engine_sized(640.0, 480.0).0;
        let host_bytes = host_engine.encode_native_snapshot();
        let host_wire_bytes = host_bytes.len() as u64;
        let id = transport
            .net()
            .unwrap()
            .begin_campaign_exit_transition(GameCode::LevelInterrupted, host_bytes)
            .unwrap();
        transport.prepare_snapshot_transition(crate::host::PendingSnapshotTransition::new(
            id,
            PendingSnapshotTransitionPayload::CampaignExit {
                exit_code: GameCode::LevelInterrupted,
                engine: None,
            },
            host_wire_bytes,
        ));
        assert!(transport.has_snapshot_transition());
        transport.commit_snapshot_transition(id).unwrap();
        let committed = transport.take_committed_snapshot_transition().unwrap();
        let PendingSnapshotTransitionPayload::CampaignExit { exit_code, engine } =
            committed.into_payload()
        else {
            panic!("aborted mission must commit a CampaignExit transition");
        };
        assert_eq!(exit_code, GameCode::LevelInterrupted);
        assert!(engine.is_none());
        assert!(!transport.has_snapshot_transition());
        assert!(client_transport.net().is_some());
        assert!(client_state.awaiting_snapshot());
        assert!(!host_state.snapshot_wait_expired(std::time::Instant::now()));
        assert!(!client_state.snapshot_wait_expired(std::time::Instant::now()));

        // Single-player emergency exit (Alt-F4 / window close with no transport)
        // is unchanged and still settles immediately as `EmergencyEnd`.
        let mut single_player = terminal_state();
        single_player.exit_code = GameCode::LevelInterrupted;
        assert!(matches!(
            single_player.settle_final_decision(DialogResult::Aborted, false),
            Some(SettledDebriefingOutcome::EmergencyEnd)
        ));
    }
}
