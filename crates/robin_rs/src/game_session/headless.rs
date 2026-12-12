//! Complete ownership and policy for a loaded true-headless mission.

use super::modal_state::ActiveModal;
use super::multiplayer::drain_mission_network;
use super::runtime::{
    FrameCommitPolicy, FrameContractStage, FrameOutcome, FramePacing, MissionHostPhase,
    MissionIngress, MissionRuntime, TickPolicy,
};
use super::session_policy::SessionModalScheduler;
use super::{StepUiGates, drain_steps};
use crate::scenario_spec::ScenarioRun;
use robin_engine::game_operation::GameCode;
use robin_engine::player_command::{PlayerCommand, PlayerInput};
use serde::{Deserialize, Serialize};

/// Frontend behavior which intentionally differs from interactive play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeadlessPolicy {
    pub(super) auto_dismiss_modals: bool,
    pub(super) exit_when_replay_finishes: bool,
}

impl HeadlessPolicy {
    pub(super) const fn replay_runner() -> Self {
        Self {
            auto_dismiss_modals: true,
            exit_when_replay_finishes: true,
        }
    }
}

/// Complete process owner returned by true-headless bootstrap.
///
/// It deliberately does not implement serde: timeline writers, network
/// handles, and rollback workers are process resources.
pub(super) struct HeadlessMission {
    pub(super) runtime: MissionRuntime,
    pub(super) policy: HeadlessPolicy,
    pub(super) modals: SessionModalScheduler,
    /// `--spec` scenario script; `None` for every other headless launch.
    pub(super) scenario: Option<ScenarioRun>,
}

/// Why the headless driver requested an outer-session exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum HeadlessFrameExit {
    Mission,
    ReplayComplete,
    /// The `--spec` scenario finished its frame budget.
    SpecComplete,
}

/// Result of one complete true-headless host iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeadlessFrameResult {
    pub(super) outcome: FrameOutcome,
    pub(super) exit: Option<HeadlessFrameExit>,
    pub(super) paused: bool,
}

/// Terminal result selected by the true-headless driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeadlessMissionOutcome {
    pub(super) code: GameCode,
    pub(super) exit: HeadlessFrameExit,
}

impl HeadlessMission {
    /// Run the complete true-headless mission without constructing graphical,
    /// input-device, menu, or native-audio shims.
    pub(super) async fn run(
        &mut self,
        args: &crate::main_entry::MissionRequest,
    ) -> Result<HeadlessMissionOutcome, super::MissionError> {
        let mut capture = args
            .config
            .cli
            .replay_hash_output
            .as_deref()
            .map(crate::replay_upgrade::HashCapture::create)
            .transpose()
            .map_err(|error| super::MissionError::replay(error.to_string()))?;
        self.runtime.timeline.replay_mut().recompute_marker_hashes = capture.is_some();
        loop {
            let frame_result = self.run_frame_with_capture(args, capture.as_mut())?;
            match frame_result.outcome {
                FrameOutcome::Exit(code) => {
                    // A spec that did not reach its frame budget has not proven
                    // what it claims: report it instead of a clean exit.
                    if frame_result.exit == Some(HeadlessFrameExit::Mission)
                        && let Some(scenario) = self.scenario.as_ref()
                        && !scenario.is_completed()
                    {
                        return Err(super::MissionError::launch(format!(
                            "scenario spec ended after {} of {} frames: the mission exited with \
                             {code:?}",
                            scenario.current_frame(),
                            scenario.total_frames()
                        )));
                    }
                    if let Some(capture) = capture.as_mut() {
                        if frame_result.exit != Some(HeadlessFrameExit::ReplayComplete) {
                            return Err(super::MissionError::replay(
                                "upgrade playback exited before replay completion",
                            ));
                        }
                        capture
                            .finish()
                            .map_err(|error| super::MissionError::replay(error.to_string()))?;
                    }
                    return Ok(HeadlessMissionOutcome {
                        code,
                        exit: frame_result
                            .exit
                            .expect("runtime exit must have a campaign finalization context"),
                    });
                }
                FrameOutcome::Continue { sleep_ms } if frame_result.paused => {
                    crate::window::sleep_ms(u64::from(sleep_ms.max(10))).await;
                }
                FrameOutcome::Continue { sleep_ms: 0 } => {
                    crate::window::yield_to_runtime().await;
                }
                FrameOutcome::Continue { sleep_ms } => {
                    crate::window::sleep_ms(u64::from(sleep_ms)).await;
                }
            }
        }
    }

    /// Run one complete true-headless frame.
    ///
    /// The method is deliberately a short ordered list of the headless
    /// contract. Modal automation and replay-completion remain explicit
    /// policy here; consuming campaign return and async host pacing remain in
    /// the outer driver.
    #[cfg(test)]
    pub(super) fn run_frame(
        &mut self,
        args: &crate::main_entry::MissionRequest,
    ) -> Result<HeadlessFrameResult, super::MissionError> {
        self.run_frame_with_capture(args, None)
    }

    fn run_frame_with_capture(
        &mut self,
        args: &crate::main_entry::MissionRequest,
        mut capture: Option<&mut crate::replay_upgrade::HashCapture>,
    ) -> Result<HeadlessFrameResult, super::MissionError> {
        let profiling = super::frame_perf::enabled();
        let total_start = super::frame_perf::start(profiling);
        let frame_started_at_ms = crate::window::process_uptime_ms();
        let net_drain = {
            let MissionRuntime {
                world, timeline, ..
            } = &mut self.runtime;
            let MissionIngress {
                host,
                manager,
                assets,
            } = world.ingress();
            drain_mission_network(
                timeline,
                host,
                manager,
                assets,
                true,
                // A pre-epoch system clock is a propagated error, never a
                // panic and never a fabricated sample.
                crate::multiplayer::try_current_epoch_ms()
                    .map_err(crate::multiplayer::MultiplayerError::from)?,
            )?
        };
        let mut network_paused = net_drain.pause_simulation;
        let mut tick_paused = self.runtime.control.manual_pause || network_paused;
        let net_inputs = net_drain.inputs;
        // Network ingress may adopt/rewind whole state, but due commands are
        // inputs to the resulting frame boundary. Capture before applying
        // them so rollback replay does not start post-command and apply the
        // journaled inputs a second time.
        let mut frame = self.runtime.begin_frame(frame_started_at_ms);
        frame.stage_commands().commands.extend(net_inputs);
        // L2 scenario specs are input to this frame's command stage, in file
        // order. A paused tick consumes neither the spec frame nor its due
        // commands.
        if !tick_paused && let Some(scenario) = self.scenario.as_mut() {
            while let Some(command) = scenario.take_due() {
                frame
                    .stage_commands()
                    .commands
                    .push(PlayerInput::host(command));
            }
        }

        let mut captured_boundary = None;
        if !tick_paused
            && self
                .runtime
                .timeline
                .replay()
                .playback()
                .is_some_and(|player| !player.is_finished())
        {
            let player = self
                .runtime
                .timeline
                .replay()
                .playback()
                .expect("active replay");
            let ordinal = player.current_frame();
            let loads_state = player.load_back_for_frame(ordinal).is_some();
            self.modals
                .checkpoint(ordinal, &self.runtime.world.view().host.effects);
            let before_hash = capture.as_ref().map(|_| {
                robin_engine::replay::state_hash(&self.runtime.world.view().manager.engine)
            });
            self.runtime.inject_next_replay_frame(&mut frame)?;
            if args.config.cli.replay_upgrade_capture {
                let view = self.runtime.world.ingress();
                let mut input = frame.authoritative_input();
                super::tick::reconstruct_live_sound_boundary(
                    &view.manager.engine,
                    view.assets,
                    &mut input,
                );
                frame.adopt_authoritative_input(input);
            }
            if capture.is_some() {
                let after_hash =
                    robin_engine::replay::state_hash(&self.runtime.world.view().manager.engine);
                captured_boundary = Some((
                    ordinal,
                    before_hash.expect("capture sampled before load"),
                    after_hash,
                    frame.authoritative_input().external_facts.sound_boundary,
                ));
            }
            if loads_state {
                self.modals.after_load_back();
            }
        }

        self.runtime
            .timeline
            .lifecycle_mut()
            .trace(FrameContractStage::PreTickCommands);
        {
            let MissionRuntime {
                world, timeline, ..
            } = &mut self.runtime;
            let view = world.ingress();
            let recovery_started = super::frame_prepare::process_pre_tick_state_hash(
                timeline,
                view.host,
                view.manager,
            )?;
            if view.host.transport.reconnecting() {
                network_paused = true;
                tick_paused = true;
            }
            if recovery_started {
                frame.discard_commands();
            }
        }
        let simulation_start = super::frame_perf::start(profiling);
        let tick_exit_code = self.runtime.run_tick(
            TickPolicy {
                skip_tick: tick_paused,
                paused: false,
            },
            &mut frame,
        );
        super::frame_perf::record(super::frame_perf::Phase::Simulation, simulation_start);
        self.runtime.drain_host_rpc(&mut frame);
        self.drain_headless_modals(&mut frame, args.config.cli.replay_upgrade_capture);
        // Cross the sound boundary exactly as the graphical driver does in
        // `finish_interactive_audio`: after the tick and the post-tick
        // RPC/modal drains, before PostInitialize, resolve the pending
        // speech FIFO through the timing catalog (mixer resolutions are
        // deliberately discarded) and queue it for the next frame's
        // admission. Playback owns its recorded boundaries, so nothing is
        // queued while playing back; the replay-upgrade capture
        // reconstruction above is untouched. An empty FIFO resolves to no
        // boundary, matching `tick_audio`.
        let boundary = {
            let playing_back = self.runtime.timeline.replay().playback().is_some();
            let view = self.runtime.world.ingress();
            super::tick::resolve_audio_boundary(
                &view.manager.engine,
                view.assets,
                Vec::new(),
                playing_back,
            )
        };
        if let Some(boundary) = boundary {
            self.runtime
                .timeline
                .lifecycle_mut()
                .queue_sound_boundary(boundary);
        }
        if let (Some(capture), Some((ordinal, before, after, sound_boundary))) =
            (capture.as_mut(), captured_boundary)
        {
            let controls = frame
                .modal_dismissals
                .iter()
                .map(|command| match command {
                    PlayerCommand::ModalDismiss { kind, result } => {
                        robin_engine::replay::ReplayHostControl::ModalDismiss {
                            modal: kind.clone(),
                            result: *result,
                        }
                    }
                    _ => unreachable!("modal journal contains a non-modal command"),
                })
                .collect();
            capture
                .record(ordinal, before, after, sound_boundary, controls)
                .map_err(|error| super::MissionError::replay(error.to_string()))?;
        }
        self.runtime
            .timeline
            .lifecycle_mut()
            .trace(FrameContractStage::ModalDrain);
        self.runtime
            .timeline
            .lifecycle_mut()
            .trace(FrameContractStage::Audio);

        // Original ordering differs here: graphical crosses this boundary
        // after presentation, but headless must do so before frame-zero
        // recorder commit and before a debugger step can advance frame one.
        // See the frame-contract tests in runtime.rs.
        self.runtime.run_post_initialize(&mut frame);
        let paused = tick_paused;
        let timeline_advances = frame.timeline_advances(!paused);
        let scenario_finished = self
            .scenario
            .as_mut()
            .is_some_and(|scenario| scenario.finish_frame(timeline_advances));
        self.commit_simulation_history(&mut frame, timeline_advances);
        self.finish_frame_recording(&mut frame);
        if let Some(player) = self.runtime.timeline.replay().playback() {
            self.modals.checkpoint(
                player.current_frame(),
                &self.runtime.world.view().host.effects,
            );
        }
        self.drain_headless_steps(!network_paused);

        let replay_finished = self
            .runtime
            .timeline
            .replay()
            .playback()
            .is_some_and(|player| player.is_finished());
        if replay_finished {
            tracing::info!("headless replay finished");
        }

        self.runtime.timeline.lifecycle_mut().begin_presentation();
        self.runtime
            .timeline
            .lifecycle_mut()
            .trace(FrameContractStage::Presentation);
        let replaying = self.runtime.timeline.replay().playback().is_some();
        if replaying && let Some(code) = tick_exit_code {
            super::session_policy::validate_replay_terminal(code, frame.post_commands())
                .expect("invalid replay terminal");
        }
        let (exit_code, exit) = if let Some(code) = tick_exit_code.filter(|_| !replaying) {
            (Some(code), Some(HeadlessFrameExit::Mission))
        } else if self.policy.exit_when_replay_finishes && replay_finished {
            (
                Some(GameCode::Quit),
                Some(HeadlessFrameExit::ReplayComplete),
            )
        } else if scenario_finished {
            // LevelInterrupted is the existing "we stopped on purpose"
            // terminal; the spec's own result is the log line above.
            (
                Some(GameCode::LevelInterrupted),
                Some(HeadlessFrameExit::SpecComplete),
            )
        } else {
            (None, None)
        };
        if exit_code.is_some() {
            self.runtime
                .timeline
                .lifecycle_mut()
                .trace(FrameContractStage::Exit);
        }
        self.runtime
            .timeline
            .lifecycle_mut()
            .trace(FrameContractStage::Pacing);
        let world_view = self.runtime.world.view();
        // A headless multiplayer host must not free-run: at a 0ms frame
        // target it advances hundreds of frames per wall-clock second,
        // every host clock sample lands beyond each peer's prediction
        // window (+25 frames), the peer drops them all, and it freezes at
        // the prediction limit forever (the Tier-2 headless deadlock).
        // There is no slowest-peer progress signal at this layer to pace
        // against (peers publish no periodic frame reports), so the host
        // paces exactly like a graphical host — realtime frame target,
        // unless `--fast-forward` or engine fast-forward says otherwise —
        // which keeps its clock inside the window of any peer running at
        // wall-clock rate. A peer slower than that can still drift out of
        // the window; the timing owner's repeated-rejection resync latch
        // is the safety net that re-anchors it by snapshot instead of
        // freezing. Single-player/replay headless (no session) and
        // multiplayer peers keep the free-running local target; the peer's
        // host deadline governs its pacing as before.
        let multiplayer_host = world_view.host.transport.net().is_some()
            && world_view.host.transport.local_seat()
                == robin_engine::player_command::PlayerId::HOST;
        let host_deadline_ms = if world_view.host.transport.net().is_some()
            && world_view.host.transport.local_seat()
                != robin_engine::player_command::PlayerId::HOST
        {
            self.runtime
                .timeline
                .multiplayer()
                .timing()
                .pacing_deadline_ms(
                    self.runtime.timeline.frame_number(),
                    crate::window::process_uptime_ms(),
                )
        } else {
            None
        };
        let outcome = self.runtime.timeline.lifecycle().plan_frame_outcome(
            crate::window::process_uptime_ms(),
            FramePacing {
                fast_forward_requested: args.config.cli.fast_forward,
                headless: !multiplayer_host,
                engine_fast_forward: world_view.manager.engine.is_fast_forward(),
                slow_motion: world_view.host.frontend.slow_motion,
                host_deadline_ms,
            },
            exit_code,
        );
        if let FrameOutcome::Continue { sleep_ms } = outcome {
            let clock_frame = self.runtime.timeline.frame_number();
            self.runtime.timeline.multiplayer_mut().publish_timing(
                &world_view.host.transport,
                clock_frame,
                sleep_ms,
            );
        }

        let result = HeadlessFrameResult {
            outcome,
            exit,
            paused,
        };
        super::frame_perf::record(super::frame_perf::Phase::Total, total_start);
        Ok(result)
    }

    /// The headless driver's only modal sink: every dismissal it performs is
    /// journaled into `frame.modal_dismissals` (and answered from the recorded
    /// queue during playback). That includes a modal a previous frame's
    /// `PostInitialize` queued after its own drain had already run — the
    /// recording is what tells playback when to reopen it.
    fn drain_headless_modals(
        &mut self,
        frame: &mut super::runtime::MissionFrame,
        upgrade_capture: bool,
    ) {
        use super::session_policy::ModalDecisionSource;
        let replaying = self.runtime.timeline.replay().playback().is_some();
        let source = if replaying {
            ModalDecisionSource::Recorded
        } else {
            ModalDecisionSource::Automatic
        };
        let MissionHostPhase { host } = self.runtime.world.host_phase();
        if replaying || self.policy.auto_dismiss_modals {
            while let Some(command) = self.modals.advance(
                &mut host.effects,
                &mut frame.replay_modal_dismissals,
                source,
            ) {
                if !replaying
                    && matches!(
                        &command,
                        PlayerCommand::ModalDismiss {
                            kind: robin_engine::player_command::ModalKind::MissionState { .. },
                            result: robin_engine::player_command::DialogResult::Completed,
                        }
                    )
                {
                    super::dispatch::dispatch_confirmed_mission_exit(
                        &host.transport,
                        &mut frame.stage_post_commands(),
                    );
                }
                frame.modal_dismissals.push(command);
                if replaying && frame.replay_modal_dismissals.is_empty() {
                    break;
                }
            }
        }
        if upgrade_capture {
            frame
                .replay_modal_dismissals
                .discard_obsolete_upgrade_popups();
        }
        frame.replay_modal_dismissals.assert_consumed();
    }

    /// Commit the outer frame before any debugger-driven forward ticks reuse
    /// the rewind/checker begin/end lifecycle. Graphical already has this
    /// ordering; headless must not leave its pending frame open across steps.
    fn commit_simulation_history(
        &mut self,
        frame: &mut super::runtime::MissionFrame,
        timeline_advances: bool,
    ) {
        let MissionRuntime {
            world, timeline, ..
        } = &mut self.runtime;
        let MissionIngress {
            host,
            manager,
            assets: _,
        } = world.ingress();
        if timeline_advances {
            timeline.commit_simulation_history(
                manager,
                frame,
                FrameCommitPolicy {
                    store_rewind_commands: true,
                },
            );
            let next_frame = timeline.advance_frame().number();
            if let Some(net) = host.transport.net()
                && host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
            {
                // Lazy: record the frame only; encode on this tick only
                // when a handshake is waiting for a snapshot.
                net.mark_initial_snapshot_dirty(next_frame, &manager.engine);
            }
        }
        frame.commit_timeline_after(timeline.current_frame());
        if !timeline_advances {
            if let Some(net) = host.transport.net()
                && host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
            {
                // Service a pending join request even while paused (the
                // slot is reused when already at this frame).
                net.mark_initial_snapshot_dirty(timeline.frame_number(), &manager.engine);
            }
            timeline.commit_paused_history(frame);
        }
    }

    fn drain_headless_steps(&mut self, allow_timeline_steps: bool) {
        if !allow_timeline_steps {
            return;
        }
        let MissionRuntime {
            world,
            timeline,
            control,
            http,
            leaderboard: _,
        } = &mut self.runtime;
        let mut active_modal: Option<ActiveModal> = None;
        drain_steps(
            http.take_pending_steps(),
            world.mutation(),
            timeline,
            &mut control.manual_pause,
            StepUiGates {
                active_modal: &mut active_modal,
                pending_terminal_debriefing: None,
                terminal_debriefing: None,
                terminal_save_manager: None,
                mission_ui_block_reason: None,
                session_modals: Some(&mut self.modals),
            },
            |_| Ok(()),
        );
    }

    fn finish_frame_recording(&mut self, frame: &mut super::runtime::MissionFrame) {
        if self.runtime.timeline.replay().is_recording() {
            self.runtime
                .timeline
                .replay_mut()
                .begin_recording(frame, true);
        }
        self.runtime.timeline.finish_recording(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::{HeadlessMission, HeadlessPolicy, SessionModalScheduler};
    use crate::game::Game;
    use crate::game_session::replay_init::ReplayAndRollback;
    use crate::game_session::runtime::{
        FrameContract, MissionControl, MissionMutation, MissionRuntime, MissionWorld,
        TimelineRuntime,
    };
    use crate::host::Host;
    use crate::multiplayer::{NetChannels, NetEvent};
    use crate::rewind::RewindBuffer;
    use robin_engine::engine::DevState;
    use robin_engine::engine_manager::EngineManager;
    use robin_engine::player_command::{PlayerCommand, PlayerId, PlayerInput};
    use std::sync::Arc;

    #[test]
    fn replay_runner_policy_keeps_current_headless_contract_explicit() {
        let policy = HeadlessPolicy::replay_runner();

        assert!(policy.auto_dismiss_modals);
        assert!(policy.exit_when_replay_finishes);
    }

    /// A modal queued at a frame boundary — `PostInitialize` runs after the
    /// frame's own modal drain — is dismissed by the next frame's driver. That
    /// dismissal must be journaled like any other: it is the record of what the
    /// session did. Dropping it silently leaves playback to reopen the modal
    /// with no acknowledgement to consume, and the *next* recorded dismissal is
    /// then orphaned (#45).
    #[test]
    fn boundary_modal_dismissal_is_journaled_for_playback() {
        use robin_engine::player_command::ModalKind;

        let (engine, assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let directory = tempfile::tempdir().expect("temp dir");
        let recording = directory.path().join("boundary.rhrec.jsonl");
        let assets_descriptor = robin_engine::mission_assets::MissionAssetDescriptor::built_in(
            "headless-boundary",
            "headless-boundary",
            "headless-boundary",
        )
        .expect("valid built-in test mission descriptor");
        let recorder = robin_engine::replay::ReplayRecorder::new(
            recording.to_str().expect("UTF-8 temp path"),
            "headless-boundary".to_owned(),
            assets_descriptor,
            3,
            engine.sim_config(),
            engine.campaign(),
        )
        .expect("create live recorder");
        let recorder = crate::replay_recording::SharedReplayRecorder::from(recorder);
        let manager = EngineManager::new(engine);
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: Arc::<crate::replay_service::ReplayService>::default()
                    .recording(),
                recorder: Some(recorder),
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(
                Host::scratch(640.0, 480.0),
                Game::default(),
                manager,
                Arc::new(assets),
                DevState::default(),
            ),
            timeline,
            control,
            None,
        );
        let mut mission = HeadlessMission {
            runtime,
            policy: HeadlessPolicy {
                auto_dismiss_modals: true,
                exit_when_replay_finishes: false,
            },
            modals: SessionModalScheduler::default(),
            scenario: None,
        };
        let request = crate::main_entry::MissionRequest::default();
        mission.run_frame(&request).expect("first frame");
        // The state a mission's PostInitialize leaves behind: a popup in the
        // host queue after this frame's modal drain has already run.
        mission
            .runtime
            .world
            .host_phase()
            .host
            .effects
            .extend_popup_texts([34]);
        mission.run_frame(&request).expect("second frame");

        assert_eq!(
            mission.runtime.world.view().host.effects.popup_text_count(),
            0,
            "the headless driver must dismiss a boundary modal, not leave it pending"
        );
        let replay = std::fs::read_to_string(&recording).expect("recorded chunk");
        let mut dismissals: Vec<ModalKind> = Vec::new();
        for line in replay.lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("recorded row");
            let Some(controls) = row
                .get("i")
                .and_then(|input| input.get("host_controls"))
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for control in controls {
                assert_eq!(
                    control.get("kind").and_then(serde_json::Value::as_str),
                    Some("modal_dismiss"),
                    "unexpected recorded host control: {control}"
                );
                assert_eq!(
                    control.get("result").and_then(serde_json::Value::as_str),
                    Some("Completed")
                );
                dismissals.push(
                    serde_json::from_value(control.get("modal").expect("modal kind").clone())
                        .expect("recorded modal kind"),
                );
            }
        }
        assert_eq!(
            dismissals,
            [ModalKind::PopupText { text_id: 34 }],
            "a boundary modal's dismissal must be recorded for playback"
        );
    }

    #[test]
    fn replay_keeps_abandoned_terminal_and_continues_through_restore() {
        use robin_engine::engine::SimulationFrameInput;
        use robin_engine::game_operation::GameCode;
        use robin_engine::replay::{
            REPLAY_SCHEMA_VERSION, ReplayFile, ReplayFrame, ReplayHeader, ReplayLoadBack,
            ReplayPlayer, ReplaySaveMarker, state_hash,
        };
        let (engine, assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let hash = state_hash(&engine);
        let stationary = SimulationFrameInput::no_hourglass().with_simulation_body_allowed(false);
        let mut terminal = SimulationFrameInput::from_player_inputs(vec![PlayerInput::host(
            PlayerCommand::QuitMissionRequested,
        )]);
        terminal.post_commands.push(
            PlayerInput::host(PlayerCommand::ApplyQuitMissionUpdates {
                exit_code: GameCode::LevelInterrupted,
                difficulty: engine.sim_config().difficulty,
                completed_at_unix_seconds: None,
                campaign_run_nonce: Some(1),
            })
            .into(),
        );
        let replay = ReplayFile {
            header: ReplayHeader {
                mission_profiles: None,
                mission_id: "headless-history".into(),
                mission_assets: robin_engine::mission_assets::MissionAssetDescriptor::built_in(
                    "headless-history",
                    "headless-history",
                    "headless-history",
                )
                .unwrap(),
                rng_seed: 0,
                sim_config: engine.sim_config(),
                spellforge_package: None,
                version: REPLAY_SCHEMA_VERSION,
                total_frames: 4,
                rankability: robin_engine::replay_rankability::ReplayRankability::rankable(),
                campaign: bitcode::encode(engine.campaign()),
            },
            frames: [stationary.clone(), terminal.clone(), stationary, terminal]
                .into_iter()
                .enumerate()
                .map(|(ordinal, input)| {
                    (
                        ordinal as u32,
                        ReplayFrame {
                            timeline_before: 0,
                            timeline_after: u32::from(ordinal % 2 == 1),
                            input,
                            host_controls: Vec::new(),
                        },
                    )
                })
                .collect(),
            hashes: [(0, hash)].into(),
            save_markers: [(
                0,
                ReplaySaveMarker {
                    state_hash: hash,
                    timeline_frame: 0,
                },
            )]
            .into(),
            load_backs: [(
                2,
                ReplayLoadBack {
                    to_frame: 0,
                    is_continue: false,
                    snapshot: None,
                },
            )]
            .into(),
        }
        .try_into()
        .unwrap();
        let manager = EngineManager::new(engine);
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: Arc::<crate::replay_service::ReplayService>::default()
                    .recording(),
                recorder: None,
                player: Some(ReplayPlayer::new(replay)),
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(
                Host::scratch(640.0, 480.0),
                Game::default(),
                manager,
                Arc::new(assets),
                DevState::default(),
            ),
            timeline,
            control,
            None,
        );
        let mut mission = HeadlessMission {
            runtime,
            policy: HeadlessPolicy::replay_runner(),
            modals: SessionModalScheduler::default(),
            scenario: None,
        };
        for _ in 0..3 {
            assert_eq!(
                mission
                    .run_frame(&crate::main_entry::MissionRequest::default())
                    .expect("network drain succeeds")
                    .exit,
                None
            );
            assert!(
                mission
                    .runtime
                    .timeline
                    .history()
                    .buffer()
                    .oldest_reachable_frame()
                    .is_none()
            );
            assert!(
                mission
                    .runtime
                    .timeline
                    .history()
                    .buffer()
                    .frame_for(0)
                    .is_none()
            );
        }
        assert_eq!(
            mission
                .run_frame(&crate::main_entry::MissionRequest::default())
                .expect("network drain succeeds")
                .exit,
            Some(super::HeadlessFrameExit::ReplayComplete)
        );
    }

    #[test]
    fn due_network_commands_are_applied_after_the_headless_checkpoint() {
        let (engine, level_assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let initial_hash = robin_engine::replay::state_hash(&engine);
        let assets = Arc::new(level_assets);
        let (channels, incoming, _outgoing, _, _) = NetChannels::new();
        let mut host = Host::scratch(640.0, 480.0);
        host.transport = crate::host::HostTransport::test_session(channels, PlayerId::HOST);
        incoming
            .send(NetEvent::Input {
                server_frame: 0,
                origin_frame: 0,
                target_frame: 0,
                input: PlayerInput::host(PlayerCommand::SetUnbindingEnabled { enabled: false }),
            })
            .expect("queue current-frame network command");
        let manager = EngineManager::new(engine);
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: std::sync::Arc::<crate::replay_service::ReplayService>::default(
                )
                .recording(),
                recorder: None,
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(
                host,
                Game::default(),
                manager,
                Arc::clone(&assets),
                DevState::default(),
            ),
            timeline,
            control,
            None,
        );
        let mut mission = HeadlessMission {
            modals: SessionModalScheduler::default(),
            runtime,
            policy: HeadlessPolicy::replay_runner(),
            scenario: None,
        };

        mission
            .run_frame(&crate::main_entry::MissionRequest::default())
            .expect("network drain succeeds");
        assert!(
            !mission
                .runtime
                .world
                .view()
                .manager
                .engine
                .sim_config()
                .enable_unbinding,
            "host-authored network settings must apply on the admitted frame"
        );

        let checkpoint = mission
            .runtime
            .timeline
            .history_mut()
            .reconstruct_fixture(&assets, 0)
            .expect("frame-0 pre-command checkpoint");
        assert_eq!(robin_engine::replay::state_hash(&checkpoint), initial_hash);
        assert_eq!(
            mission
                .runtime
                .timeline
                .history()
                .buffer()
                .commands_for(0)
                .map(|commands| commands.len()),
            Some(1)
        );
    }

    /// Minimal headless mission over a fresh engine, parameterized only by
    /// the host transport (no session vs. multiplayer host session) for the
    /// pacing probe below.
    fn pacing_probe_mission(host: Host) -> HeadlessMission {
        let (engine, level_assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let assets = Arc::new(level_assets);
        let manager = EngineManager::new(engine);
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: Arc::<crate::replay_service::ReplayService>::default()
                    .recording(),
                recorder: None,
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(host, Game::default(), manager, assets, DevState::default()),
            timeline,
            control,
            None,
        );
        HeadlessMission {
            runtime,
            policy: HeadlessPolicy::replay_runner(),
            modals: SessionModalScheduler::default(),
            scenario: None,
        }
    }

    /// The headless MP host must pace like a graphical (realtime) host or
    /// it free-runs hundreds of frames past every peer's prediction window
    /// and freezes them all; single-player headless keeps the 0ms
    /// free-run. Probed through the public per-frame outcome: a sessionless
    /// mission plans a 0ms sleep on every frame (deterministic — the
    /// saturating local target), while the multiplayer host plans a
    /// positive realtime sleep on any frame that completes inside the
    /// frame budget (retried over a few frames so a loaded host's first
    /// tick cannot flake the assertion).
    #[test]
    fn headless_multiplayer_host_paces_realtime_while_single_player_free_runs() {
        use super::super::runtime::FrameOutcome;

        let request = crate::main_entry::MissionRequest::default();
        let sleep_ms = |mission: &mut HeadlessMission| match mission
            .run_frame(&request)
            .expect("probe frame succeeds")
            .outcome
        {
            FrameOutcome::Continue { sleep_ms } => sleep_ms,
            FrameOutcome::Exit(code) => panic!("probe mission exited unexpectedly: {code:?}"),
        };

        let mut solo = pacing_probe_mission(Host::scratch(640.0, 480.0));
        for _ in 0..3 {
            assert_eq!(
                sleep_ms(&mut solo),
                0,
                "single-player headless must keep free-running at a 0ms target"
            );
        }

        // The channel ends stay alive for the whole probe (as in
        // `due_network_commands_are_applied_after_the_headless_checkpoint`);
        // dropping the outgoing receiver closes the session channel.
        let (channels, _incoming, _outgoing, _frame_cursor, _initial_snapshot) = NetChannels::new();
        let mut host = Host::scratch(640.0, 480.0);
        host.transport = crate::host::HostTransport::test_session(channels, PlayerId::HOST);
        let mut multiplayer_host = pacing_probe_mission(host);
        let mut saw_realtime_sleep = false;
        for _ in 0..10 {
            if sleep_ms(&mut multiplayer_host) > 0 {
                saw_realtime_sleep = true;
                break;
            }
        }
        assert!(
            saw_realtime_sleep,
            "a headless multiplayer host must plan realtime sleeps, not free-run"
        );
    }

    /// Build a playerless-host headless mission whose engine can produce the
    /// one catalogued exclamation the twin test drives (group
    /// `0x5742_000e`, 25 frames), mirroring the speech fixture in
    /// `multiplayer::tests::late_speech_command_resolves_at_previously_silent_boundary`.
    fn headless_speech_mission(host: Host) -> (HeadlessMission, robin_engine::element::EntityId) {
        use robin_engine::engine::{SpeechTimingCatalog, SpeechTimingGroup, SpeechTimingVariant};

        let (mut engine, mut assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let pc = crate::host::test_support::add_pc_with_status(
            &mut engine,
            10.0,
            10.0,
            robin_engine::element::Posture::Upright,
            true,
            100,
        );
        Arc::make_mut(&mut assets.profile_manager).characters =
            vec![robin_engine::profiles::CharacterProfile {
                exclamation_id: 0x5742_0000,
                ..Default::default()
            }];
        assets
            .audio
            .publish_timing(
                Default::default(),
                Arc::new(SpeechTimingCatalog {
                    groups: [(
                        0x5742_000e,
                        SpeechTimingGroup {
                            gaps: 0,
                            variants: vec![SpeechTimingVariant {
                                sample_identity: "fixture.wav".into(),
                                duration_frames: Some(25),
                            }],
                        },
                    )]
                    .into_iter()
                    .collect(),
                }),
                Default::default(),
            )
            .expect("publish fixture speech timing");
        let assets = Arc::new(assets);
        let manager = EngineManager::new(engine);
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: Arc::<crate::replay_service::ReplayService>::default()
                    .recording(),
                recorder: None,
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(
                host,
                Game::default(),
                manager,
                Arc::clone(&assets),
                DevState::default(),
            ),
            timeline,
            control,
            None,
        );
        (
            HeadlessMission {
                runtime,
                policy: HeadlessPolicy {
                    auto_dismiss_modals: true,
                    exit_when_replay_finishes: false,
                },
                modals: SessionModalScheduler::default(),
                scenario: None,
            },
            pc,
        )
    }

    /// Twin test for the headless live sound boundary: the same
    /// speech-producing scenario driven (A) through the true-headless live
    /// loop and (B) through a manual graphical-style loop that queues the
    /// deterministic boundary post-tick exactly as `finish_interactive_audio`
    /// does (mixer resolutions discarded, catalog resolution of the pending
    /// FIFO, queued only when a boundary exists). Per-frame `state_hash` and
    /// `pending_exclamations` drain must match for 120 frames, including the
    /// `HeroSpeak` frame, its boundary consumption on the next frame, and its
    /// 25-frame playing window.
    #[test]
    fn headless_live_sound_boundary_matches_graphical_queueing_over_120_frames() {
        const SPEECH_FRAME: u32 = 5;
        const FRAMES: u32 = 120;

        // The live twin's channel ends stay alive in this scope (as in
        // `due_network_commands_are_applied_after_the_headless_checkpoint`);
        // dropping the outgoing receiver closes the session channel.
        let (channels, incoming, _outgoing, _frame_cursor, _initial_snapshot) = NetChannels::new();
        let mut live_host = Host::scratch(640.0, 480.0);
        live_host.transport = crate::host::HostTransport::test_session(channels, PlayerId::HOST);
        let (mut live, live_pc) = headless_speech_mission(live_host);
        let (mut graphical, graphical_pc) = headless_speech_mission(Host::scratch(640.0, 480.0));
        let request = crate::main_entry::MissionRequest::default();
        let mut saw_pending = false;
        let mut saw_playing = false;

        for frame in 0..FRAMES {
            // Twin A: true-headless live loop (HeroSpeak arrives as a due
            // network input on its target frame).
            if frame == SPEECH_FRAME {
                incoming
                    .send(NetEvent::Input {
                        server_frame: frame,
                        origin_frame: frame,
                        target_frame: frame,
                        input: PlayerInput::host(PlayerCommand::HeroSpeak {
                            pc_id: live_pc,
                            expression: 14,
                        }),
                    })
                    .expect("queue speech input");
            }
            live.run_frame(&request)
                .unwrap_or_else(|error| panic!("headless live frame {frame}: {error:?}"));

            // Twin B: manual graphical-style loop.
            {
                let mut mission_frame = graphical.runtime.begin_frame(0);
                if frame == SPEECH_FRAME {
                    mission_frame
                        .stage_commands()
                        .commands
                        .push(PlayerInput::host(PlayerCommand::HeroSpeak {
                            pc_id: graphical_pc,
                            expression: 14,
                        }));
                }
                graphical.runtime.run_tick(
                    super::super::runtime::TickPolicy {
                        skip_tick: false,
                        paused: false,
                    },
                    &mut mission_frame,
                );
                let boundary = {
                    let playing_back = graphical.runtime.timeline.replay().playback().is_some();
                    let view = graphical.runtime.world.ingress();
                    super::super::tick::resolve_audio_boundary(
                        &view.manager.engine,
                        view.assets,
                        Vec::new(),
                        playing_back,
                    )
                };
                if let Some(boundary) = boundary {
                    graphical
                        .runtime
                        .timeline
                        .lifecycle_mut()
                        .queue_sound_boundary(boundary);
                }
                graphical.runtime.run_post_initialize(&mut mission_frame);
                graphical.commit_simulation_history(&mut mission_frame, true);
                graphical.finish_frame_recording(&mut mission_frame);
            }

            let live_engine = &live.runtime.world.view().manager.engine;
            let graphical_engine = &graphical.runtime.world.view().manager.engine;
            saw_pending |= !live_engine.sound_sim().pending_exclamations.is_empty();
            saw_playing |= !live_engine.sound_sim().playing_exclamations.is_empty();
            assert_eq!(
                robin_engine::replay::state_hash(live_engine),
                robin_engine::replay::state_hash(graphical_engine),
                "headless-live and graphical boundary queueing diverged at frame {frame}"
            );
            assert_eq!(
                live_engine.sound_sim().pending_exclamations.len(),
                graphical_engine.sound_sim().pending_exclamations.len(),
                "pending exclamations drained differently at frame {frame}"
            );
            assert_eq!(
                live_engine.sound_sim().playing_exclamations.len(),
                graphical_engine.sound_sim().playing_exclamations.len(),
                "playing exclamations diverged at frame {frame}"
            );
        }

        assert!(
            saw_pending,
            "the scenario must produce a pending exclamation"
        );
        assert!(
            saw_playing,
            "the queued boundary must move the exclamation into playing"
        );
        for mission in [&live, &graphical] {
            let engine = &mission.runtime.world.view().manager.engine;
            assert!(
                engine.sound_sim().pending_exclamations.is_empty(),
                "pending exclamations must drain identically to empty"
            );
            assert!(
                engine.sound_sim().playing_exclamations.is_empty(),
                "the 25-frame exclamation must finish within {FRAMES} frames"
            );
        }
    }

    #[test]
    fn headless_outer_frame_commits_before_forward_step_reuses_timeline_lifecycle() {
        let (engine, level_assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        let assets = Arc::new(level_assets);
        let host = Host::scratch(640.0, 480.0);
        let manager = EngineManager::new(engine);
        let timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: std::sync::Arc::<crate::replay_service::ReplayService>::default(
                )
                .recording(),
                recorder: None,
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Headless,
            false,
            true,
        );
        let control = MissionControl::new(
            false,
            manager.engine.weather().night_color,
            manager.engine.weather().ambiance,
        );
        let runtime = MissionRuntime::new(
            crate::http_server::SessionIngress::detached_for_test(),
            MissionWorld::new(
                host,
                Game::default(),
                manager,
                Arc::clone(&assets),
                DevState::default(),
            ),
            timeline,
            control,
            None,
        );
        let mut mission = HeadlessMission {
            modals: SessionModalScheduler::default(),
            runtime,
            policy: HeadlessPolicy::replay_runner(),
            scenario: None,
        };
        let mut frame = mission.runtime.begin_frame(0);
        mission.runtime.run_tick(
            super::TickPolicy {
                skip_tick: false,
                paused: false,
            },
            &mut frame,
        );

        // This is the ordering enforced by run_frame: publish the normal
        // frame before run_forward_ticks opens and commits its own frame.
        mission.commit_simulation_history(&mut frame, true);
        let advanced = {
            let MissionRuntime {
                world, timeline, ..
            } = &mut mission.runtime;
            let MissionMutation {
                host,
                game,
                manager,
                assets,
                dev,
            } = world.mutation();
            let mut modal_policy = crate::http_server::StepModalPolicy::default();
            crate::game_session::tick::run_forward_ticks(
                crate::game_session::tick::StepWorld {
                    manager,
                    host,
                    assets,
                    dev,
                    game,
                },
                timeline,
                1,
                &mut modal_policy,
            )
            .expect("forward step after outer commit")
            .0
        };

        assert_eq!(advanced, 1);
        assert_eq!(mission.runtime.timeline.frame_number(), 2);
        assert!(
            mission
                .runtime
                .timeline
                .history()
                .buffer()
                .commands_for(0)
                .is_some()
        );
        assert!(
            mission
                .runtime
                .timeline
                .history()
                .buffer()
                .commands_for(1)
                .is_some()
        );
    }
}
