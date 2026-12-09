//! Mission-scoped query and command dispatch; transport routing stays outside.

use super::*;

impl SessionIngress {
    pub(crate) fn drain(
        &mut self,
        engine: &mut Engine,
        frontend: &mut crate::host::HostFrontend,
        transport: &crate::host::HostTransport,
        assets: &LevelAssets,
        post_commands: &mut FrameCommands,
        session: SessionFacts,
        sherwood: Option<crate::sherwood_hud::SherwoodHudDebug>,
    ) -> Vec<engine_api::ExternalAction> {
        let mut selected = frontend.selected_view_element();
        let mut external_actions = Vec::new();
        self.drain_with_capabilities(
            engine,
            assets,
            &mut selected,
            Some(transport),
            post_commands,
            &mut external_actions,
            DispatchCapabilities::Interactive {
                frontend,
                local_seat: transport.local_seat(),
                sherwood,
            },
            Some(session),
        );
        external_actions
    }

    /// Drain requests for a headless tool that owns an [`Engine`] directly.
    ///
    /// This is the small counterpart to [`SessionIngress::drain`] used by deterministic
    /// replay/debug runners. Requests which need the renderer or live host UI are
    /// rejected, while engine inspection, script/native calls, player commands,
    /// and the pause/step queue remain available.
    pub fn drain_headless(
        &mut self,
        engine: &mut Engine,
        assets: &LevelAssets,
        selected_view_element: &mut Option<engine_element::EntityId>,
    ) -> FrameCommands {
        let mut commands = FrameCommands::new();
        let mut external_actions = Vec::new();
        self.drain_with_capabilities(
            engine,
            assets,
            selected_view_element,
            None,
            &mut commands,
            &mut external_actions,
            DispatchCapabilities::Headless,
            None,
        );
        commands
    }

    /// Admission, taint accounting and routing have one ordering for every
    /// runner. Only the named presentation/diagnostic capabilities differ.
    fn drain_with_capabilities(
        &mut self,
        engine: &mut Engine,
        assets: &LevelAssets,
        selected_view_element: &mut Option<engine_element::EntityId>,
        transport: Option<&crate::host::HostTransport>,
        commands: &mut FrameCommands,
        external_actions: &mut Vec<engine_api::ExternalAction>,
        mut capabilities: DispatchCapabilities<'_>,
        session: Option<SessionFacts>,
    ) {
        let net = transport.and_then(crate::host::HostTransport::net);
        for req in self.take_requests() {
            if !req.admit_unless_deferred() {
                continue;
            }
            self.observe_ranked_input_taint(&req.payload);
            match req.payload.classify() {
                RoutedRequest::HostDebug => {
                    req.response_tx
                        .send(capabilities.host_debug(engine, assets));
                }
                RoutedRequest::Query(QueryRequest::EngineDump) => {
                    req.response_tx.send(capabilities.engine_dump(engine));
                }
                RoutedRequest::Query(query) => {
                    req.response_tx.send(dispatch_query(query, engine, assets))
                }
                RoutedRequest::Deferred(request) => {
                    self.defer_request(request, req.response_tx, capabilities.has_presentation())
                }
                RoutedRequest::Process(request) => self.dispatch_process(request, req.response_tx),
                RoutedRequest::Command(command) => {
                    let reply = dispatch_command(
                        command,
                        engine,
                        assets,
                        selected_view_element,
                        net,
                        capabilities.local_seat(),
                        commands,
                        external_actions,
                    );
                    capabilities.publish_selection(*selected_view_element);
                    req.response_tx.send(reply);
                }
            }
        }
        // The last completed boundary is what `/state` answers with, including
        // after this mission is gone. Publishing here (not in the listener) keeps
        // the snapshot authoritative: it is the engine the tick just used.
        crate::observability::publish_state(snapshot_state(
            engine,
            assets,
            self.replay_status(),
            transport,
            session,
        ));
    }
}

/// Live capabilities are borrowed for one drain, never saved or reconstructed.
enum DispatchCapabilities<'a> {
    Interactive {
        frontend: &'a mut crate::host::HostFrontend,
        local_seat: robin_engine::player_command::PlayerId,
        sherwood: Option<crate::sherwood_hud::SherwoodHudDebug>,
    },
    Headless,
}

impl DispatchCapabilities<'_> {
    fn has_presentation(&self) -> bool {
        matches!(self, Self::Interactive { .. })
    }

    /// The seat this process is admitted as, or `None` for a headless runner
    /// whose engine has no session behind it.
    fn local_seat(&self) -> Option<robin_engine::player_command::PlayerId> {
        match self {
            Self::Interactive { local_seat, .. } => Some(*local_seat),
            Self::Headless => None,
        }
    }

    fn engine_dump(&self, engine: &Engine) -> Reply {
        // Original-parity runners own a nonserializable RNG source. Their
        // established diagnostic policy removes it from a clone only; the
        // interactive endpoint deliberately retains its full-snapshot policy.
        let value = match self {
            Self::Headless => {
                engine_dump_json(&engine.diagnostic_snapshot_without_original_rng_replay())
            }
            Self::Interactive { .. } => engine_dump_json(engine),
        };
        value
            .map(ReplyBody::Json)
            .map_err(|error| RpcError::internal(format!("engine serialize: {error}")))
    }

    fn host_debug(&self, engine: &Engine, assets: &LevelAssets) -> Reply {
        match self {
            Self::Interactive {
                frontend,
                local_seat,
                sherwood,
            } => Ok(snapshot_host_debug(engine, frontend, *local_seat, assets, *sherwood).into()),
            Self::Headless => Err(RpcError::unavailable_capability(
                "host-debug is unavailable in a headless runner",
            )),
        }
    }

    fn publish_selection(&mut self, selected: Option<engine_element::EntityId>) {
        if let Self::Interactive { frontend, .. } = self {
            frontend.set_selected_view_element(selected);
        }
    }
}

fn admit_external_actions(
    engine: &mut Engine,
    assets: &LevelAssets,
    actions: Vec<engine_api::ExternalAction>,
    journal: &mut Vec<engine_api::ExternalAction>,
) -> Result<Vec<engine_api::ExternalActionResult>, RpcError> {
    let output = engine
        .advance_frame(
            assets,
            engine_api::SimulationFrameInput::no_hourglass()
                .with_post_external_actions(actions.clone()),
        )
        .map_err(|error| {
            let message = format!("developer action frame admission failed: {error}");
            match error {
                engine_api::FrameAdvanceError::RankedSimulationSettingCommandRejected {
                    ..
                } => RpcError::invalid_request(message),
                engine_api::FrameAdvanceError::RankedSimulationConfigViolation { .. }
                | engine_api::FrameAdvanceError::SpellforgeMissionAborted { .. }
                | engine_api::FrameAdvanceError::DirectorCompletionRejected { .. }
                | engine_api::FrameAdvanceError::SoundBoundaryRejected { .. }
                | engine_api::FrameAdvanceError::RecordedDropAleRouteRejected { .. } => {
                    RpcError::internal(message)
                }
            }
        })?;
    journal.extend(actions);
    Ok(output.external_action_results)
}

/// One authoritative mission end, shared by `/mission-result` and the console
/// cheats that end a mission. Ending is the session authority's decision: a
/// client that latched one locally would end a mission its host is still
/// running, and the next host snapshot would contradict it.
fn end_mission(
    result: robin_engine::game_operation::MissionResult,
    net: Option<&crate::multiplayer::NetChannels>,
    local_seat: Option<robin_engine::player_command::PlayerId>,
    frame_commands: &mut FrameCommands,
) -> Reply {
    if net.is_some()
        && !matches!(
            local_seat,
            Some(robin_engine::player_command::PlayerId::HOST)
        )
    {
        return Err(RpcError::unavailable_capability(
            "only the multiplayer host can end the session's mission".to_owned(),
        ));
    }
    // The decision is a command, not a host-local mutation: every seat applies
    // the same flag at the same frame, and the tick's own mission phase turns it
    // into the code, the debriefing and the campaign handoff a script-driven end
    // reaches.
    let command = robin_engine::player_command::PlayerCommand::ForceMissionEnd { result };
    if let Some(net) = net {
        net.send_input(command)
            .map_err(RpcError::unavailable_capability)?;
    } else {
        frame_commands.push(command);
    }
    // A win no longer ends the mission in this frame: it raises the 235 leave
    // prompt and the mission keeps running, so name the code this tick returns.
    let operation = if result == robin_engine::game_operation::MissionResult::Won {
        robin_engine::game_operation::GameCode::LevelInProgress.wire_name()
    } else {
        result.game_code().wire_name()
    };
    Ok(ReplyBody::Json(serde_json::json!({
        "ok": true,
        "result": result,
        "operation": operation,
    })))
}

fn dispatch_command(
    payload: CommandRequest,
    engine: &mut Engine,
    assets: &LevelAssets,
    selected_view_element: &mut Option<engine_element::EntityId>,
    net: Option<&crate::multiplayer::NetChannels>,
    local_seat: Option<robin_engine::player_command::PlayerId>,
    frame_commands: &mut FrameCommands,
    external_actions: &mut Vec<engine_api::ExternalAction>,
) -> Reply {
    match payload {
        CommandRequest::Native { name, args, this } => {
            let results = admit_external_actions(
                engine,
                assets,
                vec![engine_api::ExternalAction::Native {
                    name,
                    args,
                    this_actor: this,
                }],
                external_actions,
            )?;
            match results.into_iter().next() {
                Some(engine_api::ExternalActionResult::Native(result)) => result
                    .map(|value| ReplyBody::Json(serde_json::json!({"return": value})))
                    .map_err(RpcError::invalid_request),
                _ => Err(RpcError::internal(
                    "native frame admission returned no native result",
                )),
            }
        }
        CommandRequest::Batch(calls) => {
            let actions = calls
                .into_iter()
                .map(|call| engine_api::ExternalAction::Native {
                    name: call.op,
                    args: call.args,
                    this_actor: call.this,
                })
                .collect();
            let results = admit_external_actions(engine, assets, actions, external_actions)?
                .into_iter()
                .map(|result| match result {
                    engine_api::ExternalActionResult::Native(Ok(value)) => {
                        serde_json::json!({"return": value})
                    }
                    engine_api::ExternalActionResult::Native(Err(error)) => {
                        serde_json::json!({"error": error})
                    }
                    _ => serde_json::json!({"error": "non-native batch result"}),
                })
                .collect::<Vec<_>>();
            Ok(ReplyBody::Json(serde_json::json!({"results": results})))
        }
        CommandRequest::Console(cmd) => {
            // HTTP forces the full developer parser, but it has no live
            // `DevState`. Presentation-only commands therefore stay outside
            // the authoritative journal and report that limitation.
            let Some(command) = robin_engine::console::parse_with_final(&cmd, false) else {
                return Ok(ReplyBody::Json(frame_console_response_to_json(
                    engine_api::FrameConsoleResponse::Unknown,
                )));
            };
            // A console mission end is the same decision as `/mission-result`.
            // Route it through the authoritative command so every seat applies
            // it in one frame; the local cheat path would leave the host ahead
            // of its peers and finalize achievements inside a rollback.
            if let Some(result) = command.mission_result() {
                return end_mission(result, net, local_seat, frame_commands);
            }
            if command.is_host_only() {
                return Ok(ReplyBody::Json(frame_console_response_to_json(
                    engine_api::FrameConsoleResponse::NotImplemented(
                        "host-only console command over HTTP".to_owned(),
                    ),
                )));
            }
            let results = admit_external_actions(
                engine,
                assets,
                vec![engine_api::ExternalAction::ConsoleCommand {
                    command,
                    selected_view_element: *selected_view_element,
                }],
                external_actions,
            )?;
            match results.into_iter().next() {
                Some(engine_api::ExternalActionResult::ConsoleCommand {
                    response,
                    selected_view_element: selected,
                }) => {
                    *selected_view_element = selected;
                    Ok(ReplyBody::Json(frame_console_response_to_json(response)))
                }
                _ => Err(RpcError::internal(
                    "console frame admission returned no console result",
                )),
            }
        }
        CommandRequest::MissionResult(result) => {
            end_mission(result, net, local_seat, frame_commands)
        }
        CommandRequest::Player(cmd) => {
            // A campaign choice is host-authoritative session state. The
            // server refuses a peer's copy on the wire, so only the host's
            // command is a commit and earns a durable event. `mission_idx:
            // None` re-commits the standing choice — a no-op proposal, not a
            // new choice.
            let committed_choice = match &cmd {
                robin_engine::player_command::PlayerCommand::CampaignSelectNextMission {
                    mission_idx: Some(index),
                } if net.is_none()
                    || local_seat == Some(robin_engine::player_command::PlayerId::HOST) =>
                {
                    Some(*index)
                }
                _ => None,
            };
            // In multiplayer, route the command over the wire so every
            // peer applies it at the same `target_frame`.  The local
            // engine doesn't mutate here; the echo lands via
            // `drain_net_inputs` at `sim_frame + INPUT_DELAY_FRAMES`.
            if let Some(net) = net {
                net.send_input(cmd)
                    .map_err(RpcError::unavailable_capability)?;
            } else {
                frame_commands.push(cmd);
            }
            // One event per admitted commit, from the same helper the mouse
            // site uses. A headless runner has no admitted seat, so there is
            // no committing seat to name.
            if let (Some(index), Some(seat)) = (committed_choice, local_seat) {
                crate::observability::campaign_choice(index, seat);
            }
            Ok(ReplyBody::Json(serde_json::json!({"ok": true})))
        }
        CommandRequest::BugReport { description, note } => {
            // The bundle is the evidence: reserve its directory now, so this
            // answer can name it, and let the next frame boundary gather the
            // game state and write it off the frame loop.
            #[cfg(not(target_arch = "wasm32"))]
            {
                let directory = crate::bug_bundle::reserve(crate::bug_bundle::Origin::Http)
                    .map_err(|error| {
                        RpcError::invalid_request(format!(
                            "cannot reserve a bug-report bundle: {error:#}"
                        ))
                    })?;
                let bundle = directory.display().to_string();
                crate::bug_bundle::enqueue(
                    directory,
                    &description,
                    &note,
                    crate::bug_bundle::Origin::Http,
                )
                .map_err(|error| RpcError::invalid_request(format!("{error:#}")))?;
                Ok(ReplyBody::Json(serde_json::json!({
                    "bundle": bundle,
                    "queued": true,
                    "written_at": "the next mission frame boundary",
                    "endpoint_configured": crate::bug_bundle::endpoint_configured(),
                })))
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = (description, note);
                Err(RpcError::unavailable_capability(
                    "browser builds have no local bug-report bundle",
                ))
            }
        }
    }
}

pub(super) fn dispatch_query(query: QueryRequest, engine: &Engine, assets: &LevelAssets) -> Reply {
    match query {
        QueryRequest::EngineDump => engine_dump_json(engine)
            .map(ReplyBody::Json)
            .map_err(|e| RpcError::internal(format!("engine serialize: {e}"))),
        QueryRequest::LevelAssets => level_assets_json(engine, assets)
            .map(ReplyBody::Json)
            .map_err(|e| RpcError::internal(format!("level assets serialize: {e}"))),
        QueryRequest::Script => Ok(ReplyBody::Json(snapshot_script(engine))),
        QueryRequest::Decompile { class } => {
            Ok(ReplyBody::Json(decompile_script(engine, class.as_deref())))
        }
    }
}

impl SessionIngress {
    fn dispatch_process(&self, request: ProcessRequest, response: Responder) {
        let Some((exports, launches)) = &self.replay_capabilities else {
            response.send(Err(RpcError::unavailable_capability(
                "replay transport capabilities were not attached",
            )));
            return;
        };
        match request {
            ProcessRequest::ExportReplay => start_replay_export(exports, response),
            ProcessRequest::LoadReplay { data, paused } => {
                response.send(decode_load_replay(launches, &data, paused))
            }
        }
    }
}

pub(super) fn start_replay_export(
    exports: &crate::replay_service::ReplayExports,
    response_tx: Responder,
) {
    response_tx.send(Ok(ReplyBody::ReplayExport(exports.export())));
}

/// Drain process requests while no mission is active.
pub(super) fn drain_pre_engine(server: &HttpServer) {
    let pending = {
        let mut q = server.queue.lock().expect("queue mutex poisoned");
        q.take_idle()
    };
    for req in pending {
        if !req.response_tx.admit() {
            continue;
        }
        match req.payload {
            HttpPayload::GetReplay => start_replay_export(&server.replay_exports, req.response_tx),
            HttpPayload::LoadReplay { data, paused } => {
                let reply = decode_load_replay(&server.replay_launches, &data, paused);
                req.response_tx.send(reply);
            }
            _ => req.response_tx.send(Err(RpcError::unavailable_capability(
                "engine not ready — only `load-replay`, `get-replay`, and `info` work during --wait-for-command"
            ))),
        }
    }
}

/// Parse a production replay payload and admit it to the pending slot. Both
/// browser and native RPC accept exactly the canonical compact envelope.
pub(super) fn decode_load_replay(
    launches: &crate::replay_service::ReplayLaunches,
    data: &[u8],
    paused: bool,
) -> Reply {
    let replay = crate::replay_format::decode_compact_for_public_playback(data)
        .map(|(_, replay)| replay)
        .map_err(|error| RpcError::replay_load("decode compact replay", error))?;
    let frame_count = replay.frame_count();
    let seed = replay.header().rng_seed;
    launches
        .admit_pending(crate::replay_service::PendingReplay {
            data: replay,
            paused,
        })
        .map_err(RpcError::capacity)?;
    Ok(ReplyBody::Json(serde_json::json!({
        "ok": true,
        "frames": frame_count,
        "rng_seed": seed,
        "paused": paused,
        "note": "pending — takes effect on next mission init (restart mission to apply)",
    })))
}
