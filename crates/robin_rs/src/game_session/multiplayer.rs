//! Multiplayer session helpers extracted from `game_session`:
//! transport setup, per-frame net input drain, and rollback on
//! late inputs.

use super::runtime::TimelineFrame;
use crate::host::Host;
use crate::rewind::RewindBuffer;
use robin_engine::engine::{Engine, LevelAssets};
use robin_engine::engine_manager as engine_manager_api;
use robin_engine::multiplayer::ModalInstanceId;
use robin_engine::player_command::ModalKind;
use robin_engine::player_command::PlayerCommand;
use robin_engine::player_command::PlayerInput;
use robin_engine::sim_timeline::RestorePolicy;
use robin_engine::spellforge::SpellforgeRuntime;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MultiplayerAdmissionEvent {
    Disconnected,
    InitialSnapshotAdopted {
        frame: u32,
    },
    HostResynchronizing {
        frame: u32,
    },
    /// The host committed a snapshot transition: the replacement mission's
    /// readiness starts from scratch, so the host is again waiting for its
    /// BeginSim instead of running the previous generation's barrier.
    SnapshotTransitionCommitted,
    BeginSim {
        frame: u32,
        start_epoch_ms: u64,
    },
    /// The wall-clock start gate reached its frame; `WaitingForStart` becomes
    /// `Running`. The trigger carries the barrier it opens.
    StartGateOpened {
        frame: u32,
        start_epoch_ms: u64,
    },
}

fn canonicalize_player_input_order(inputs: &mut [PlayerInput]) {
    inputs.sort_by_key(|input| input.player_id.0);
}

/// Why an authoritative multiplayer mission session failed.
///
/// Not serde: carries the transport's `NetFatal` and source errors.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MultiplayerSessionError {
    /// The running session broke a protocol, transport or snapshot rule.
    #[error("multiplayer protocol failure: {0}")]
    Protocol(#[from] SessionProtocolFailure),
    /// The session could not be established before Engine construction.
    #[error(transparent)]
    Setup(#[from] SessionSetupFailure),
}

/// Payload of [`MultiplayerSessionError::Protocol`]. Each `Display` is the
/// text that followed "multiplayer protocol failure: " before these errors
/// were typed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionProtocolFailure {
    #[error("fatal multiplayer session error: transport worker closed its event channel")]
    TransportClosed,
    #[error("fatal multiplayer session error: {0}")]
    TransportFatal(#[source] robin_engine::multiplayer::NetFatal),
    #[error(
        "fatal multiplayer session error: Welcome/reconnect mission construction state changed"
    )]
    MissionConfigChanged,
    #[error(
        "fatal multiplayer session error: host offered distributed mod {} after gameplay admission",
        robin_engine::spellforge::hex_hash(.full_mod_sha256)
    )]
    LateContentOffer { full_mod_sha256: [u8; 32] },
    #[error(
        "fatal multiplayer session error: host sent distributed-mod chunk {} at offset {offset} after gameplay admission",
        robin_engine::spellforge::hex_hash(.full_mod_sha256)
    )]
    LateContentChunk {
        full_mod_sha256: [u8; 32],
        offset: u64,
    },
    /// A prepared transition outlived its own acknowledge-and-commit budget.
    #[error(
        "fatal multiplayer session error: snapshot transition {id:?} stayed prepared for {age_ms} ms, past its {budget_ms} ms budget"
    )]
    TransitionExpired {
        id: robin_engine::multiplayer::SnapshotTransitionId,
        age_ms: u64,
        budget_ms: u64,
    },
    /// An admission phase never received the message that would release it.
    #[error(
        "fatal multiplayer session error: no admission progress for {waited_ms} ms in {}",
        state.label()
    )]
    AdmissionTimeout {
        state: super::runtime::MultiplayerAdmission,
        waited_ms: u64,
    },
    /// A session invariant the host must uphold was violated.
    #[error("{0}")]
    Invariant(&'static str),
    /// An engine channel operation failed; the engine reports it as text.
    #[error("{context}: {detail}")]
    Channel {
        context: &'static str,
        detail: String,
    },
    /// The engine snapshot codec reports decode failures as text.
    #[error("multiplayer: failed to deserialize frame-0 host snapshot: {0}")]
    InitialSnapshotDecode(String),
    #[error("multiplayer: failed to deserialize host snapshot at frame {frame}: {detail}")]
    SnapshotDecode { frame: u32, detail: String },
    #[error("multiplayer: failed to attach frame-0 Spellforge runtime: {0}")]
    InitialSpellforgeAttach(String),
    #[error("multiplayer: failed to attach Spellforge runtime at frame {frame}: {detail}")]
    SpellforgeAttach { frame: u32, detail: String },
    #[error(
        "multiplayer: rejected incompatible frame-0 host snapshot: {0}. Host and client must use matching game data and mission mods; check for local overlays replacing the selected level"
    )]
    InitialSnapshotIncompatible(#[source] robin_engine::engine::SnapshotRestoreError),
    #[error("multiplayer: rejected incompatible host snapshot at frame {frame}: {source}")]
    SnapshotIncompatible {
        frame: u32,
        #[source]
        source: robin_engine::engine::SnapshotRestoreError,
    },
    #[error("multiplayer snapshot transition payload is invalid: {0}")]
    TransitionPayload(#[source] serde_json::Error),
    /// anyhow keeps its context chain only in the alternate format.
    #[error("multiplayer snapshot transition current schema is invalid: {0:#}")]
    TransitionSchema(anyhow::Error),
    #[error("multiplayer campaign snapshot is invalid: {0}")]
    CampaignSnapshotDecode(String),
    #[error("multiplayer campaign snapshot cannot be adopted: {0}")]
    CampaignSnapshotAdopt(#[source] robin_engine::engine::SnapshotRestoreError),
    /// The host transport reports a rejected commit as text.
    #[error("{0}")]
    TransitionCommit(String),
    /// The sender's declared state hash does not match the snapshot the
    /// receiver decoded or adopted.
    #[error(
        "multiplayer: {transfer} at frame {frame} state hash mismatch: sender declared {declared:016x}, receiver computed {observed:016x}"
    )]
    SnapshotHashMismatch {
        transfer: &'static str,
        frame: u32,
        declared: u64,
        observed: u64,
    },
    /// The sender's declared state hash does not match the transition state
    /// the receiver decoded or adopted.
    #[error(
        "multiplayer: {transfer} state hash mismatch: sender declared {declared:016x}, receiver computed {observed:016x}"
    )]
    TransitionHashMismatch {
        transfer: &'static str,
        declared: u64,
        observed: u64,
    },
    #[error("invalid multiplayer admission ordering: state {state:?}, event {event:?}")]
    AdmissionOrdering {
        state: super::runtime::MultiplayerAdmission,
        event: MultiplayerAdmissionEvent,
    },
    /// A `BeginSim` tried to move the authoritative host off its own frame.
    #[error(
        "fatal multiplayer session error: host BeginSim announced frame {announced} but the host is at frame {host}"
    )]
    HostBeginFrame { announced: u32, host: u32 },
}

/// Why a multiplayer session could not be established. Each `Display` is
/// the exact text the setup path reported before these errors were typed.
#[cfg_attr(
    not(all(feature = "multiplayer", not(target_arch = "wasm32"))),
    allow(
        dead_code,
        reason = "browser builds never host and builds without multiplayer only refuse"
    )
)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionSetupFailure {
    /// The launch requests an impossible multiplayer combination.
    #[error("{0}")]
    InvalidLaunch(std::borrow::Cow<'static, str>),
    /// This build or platform cannot provide the requested role.
    #[cfg_attr(
        all(feature = "multiplayer", not(target_arch = "wasm32")),
        allow(
            dead_code,
            reason = "only browser builds and builds without multiplayer refuse a role"
        )
    )]
    #[error("{0}")]
    Unavailable(&'static str),
    /// The multiplayer transport refused the operation.
    #[error(transparent)]
    Multiplayer(#[from] crate::multiplayer::MultiplayerError),
    #[error("multiplayer: {context}: {source}")]
    Transport {
        context: &'static str,
        #[source]
        source: crate::multiplayer::MultiplayerError,
    },
    /// Starting or connecting the transport failed.
    #[error("multiplayer: {context}: {source}")]
    Io {
        context: std::borrow::Cow<'static, str>,
        #[source]
        source: std::io::Error,
    },
    /// A local collaborator (application context, engine channels,
    /// distributed-mod admission) reported its failure as text.
    #[error("multiplayer: {context}: {detail}")]
    Local {
        context: &'static str,
        detail: String,
    },
    /// The engine channel refused the session identity; it reports text.
    #[error("multiplayer: {0}")]
    SessionIdentity(String),
    /// The launch's preparation file system is unavailable.
    #[error("{0}")]
    Preparation(String),
    /// Offered or preflighted host content does not match.
    #[error("multiplayer: {0}")]
    Content(std::borrow::Cow<'static, str>),
    #[error("multiplayer: {0}")]
    WelcomeTimeout(&'static str),
    #[error("multiplayer: authoritative Welcome is not available")]
    WelcomeUnavailable,
    #[error("multiplayer: host mission `{host}` does not match requested mission `{requested}`")]
    MissionMismatch { host: String, requested: String },
    #[error(
        "multiplayer: host requires voice pack `{0}` for deterministic speech timing, but that validated pack is not installed"
    )]
    MissingVoicePack(String),
}

fn require_protocol(condition: bool, message: &'static str) -> Result<(), MultiplayerSessionError> {
    if condition {
        Ok(())
    } else {
        Err(SessionProtocolFailure::Invariant(message).into())
    }
}

/// An engine channel call failed with text `detail`.
fn channel_failure(context: &'static str, detail: String) -> MultiplayerSessionError {
    SessionProtocolFailure::Channel { context, detail }.into()
}

/// The host snapshot at `frame` is exactly the state its sender declared.
fn require_snapshot_hash(
    transfer: &'static str,
    frame: u32,
    declared: u64,
    observed: u64,
) -> Result<(), MultiplayerSessionError> {
    if declared == observed {
        Ok(())
    } else {
        Err(SessionProtocolFailure::SnapshotHashMismatch {
            transfer,
            frame,
            declared,
            observed,
        }
        .into())
    }
}

/// The transition state is exactly the state its sender declared.
fn require_transition_hash(
    transfer: &'static str,
    declared: u64,
    observed: u64,
) -> Result<(), MultiplayerSessionError> {
    if declared == observed {
        Ok(())
    } else {
        Err(SessionProtocolFailure::TransitionHashMismatch {
            transfer,
            declared,
            observed,
        }
        .into())
    }
}

/// Announce this peer as ready for `frame` and record it.
///
/// The host's start barrier counts exactly these announcements, so the event
/// names the same frame the wire message does; one helper for every path keeps
/// a missed announcement visible as a missing event rather than as a silent
/// copy of the wrong wording.
fn publish_ready_to_sim(
    transport: &crate::host::HostTransport,
    frame: u32,
) -> Result<(), MultiplayerSessionError> {
    let net = transport
        .net()
        .expect("readiness is published only on an admitted session");
    net.send_ready_to_sim(frame).map_err(|error| {
        channel_failure("fatal multiplayer readiness publication failure", error)
    })?;
    crate::observability::event(
        crate::observability::EventKind::BarrierReached,
        format!("multiplayer: ready-to-sim announced for frame {frame}"),
    )
    .seat(transport.local_seat())
    .frame(frame)
    .field("barrier", "ready_to_sim")
    .record();
    Ok(())
}

/// Record one page the host continued past without every acknowledgement.
///
/// Called from the session's own modal service, at the instant the engine
/// decides the wait is over, so the fact survives a run with no modal surface
/// bound and there is no second copy to drift from.
pub(crate) fn record_modal_expiry(instance: ModalInstanceId, kind: &ModalKind, missing: &[u8]) {
    crate::observability::event(
        crate::observability::EventKind::ModalExpired,
        format!(
            "multiplayer: modal acknowledgement expired for {kind:?}; the host continued without seats {missing:?}"
        ),
    )
    .field("instance", instance)
    .field("modal", format!("{kind:?}"))
    .field("missing_seats", missing)
    .warn()
    .record();
}

/// Stop prediction immediately; the existing transport recovery supplies a
/// fresh host snapshot and readiness barrier before gameplay resumes.
pub(super) fn reconnect_desynced_client(
    host: &mut Host,
    timeline: &mut super::runtime::TimelineRuntime,
    reason: String,
) -> Result<(), MultiplayerSessionError> {
    let seat = host.transport.local_seat();
    require_protocol(
        seat != robin_engine::player_command::PlayerId::HOST,
        "authoritative host cannot recover from a client hash mismatch",
    )?;
    let net = host
        .transport
        .net()
        .expect("hash comparison requires a session");
    net.reconnect_for_snapshot(seat, reason)
        .map_err(|error| channel_failure("failed to request desync snapshot recovery", error))?;
    net.set_gameplay_input_enabled(false);
    host.transport.await_authoritative_snapshot();
    timeline.network_mut().abandon_prediction();
    timeline.apply_multiplayer_admission_events(&[MultiplayerAdmissionEvent::Disconnected])?;
    Ok(())
}

pub(crate) struct NetDrainResult {
    /// Inputs scheduled for the current frame. The caller applies these
    /// and records them in the per-frame command log.
    pub inputs: Vec<PlayerInput>,
    /// True when multiplayer adopted or rewound simulation state. Any
    /// short-horizon diagnostic history captured before that point
    /// belongs to the previous timeline and must be discarded.
    pub rewrote_sim_state: bool,
    /// Admission events in exact wire-drain order. Snapshot events are only
    /// emitted after decode and adoption have succeeded.
    pub(super) admission_events: Vec<MultiplayerAdmissionEvent>,
    /// Network-owned pause sources after admission and host-clock scheduling.
    pub(super) pause_simulation: bool,
    /// Latest host clock phase sample observed this drain:
    /// `(host_frame, ms_until_next_frame)`.
    pub latest_host_clock_sample: Option<(u32, u32)>,
    /// Rollback diagnostic from this drain, if a late input rewrote
    /// the local timeline.
    pub rollback: Option<MultiplayerRollbackTelemetry>,
    /// Authoritative wire cursor adopted during this drain. The timeline
    /// owner applies this after all events have been processed.
    pub(super) adopted_frame: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct MultiplayerRollbackTelemetry {
    pub(super) path: &'static str,
    pub(super) earliest_frame: u32,
    pub(super) target_frame: u32,
    pub(super) late_input_count: usize,
    pub(super) replayed_frames: u32,
    /// Whole rollback, including the restore and every replayed frame.
    pub(super) total: Duration,
    pub(super) restore: Duration,
    /// Every replayed frame together; the four fields below split it.
    pub(super) replay: Duration,
    pub(super) replay_remember: Duration,
    pub(super) replay_command_lookup: Duration,
    pub(super) replay_apply: Duration,
    pub(super) replay_tick: Duration,
}

/// Engine replay timings arrive as raw microsecond counts.
// TODO: switch `robin_engine::sim_timeline::ReplayFrameTiming` to `Duration`
// fields as well; it is outside this module's ownership.
fn duration_from_micros(micros: u128) -> Duration {
    Duration::from_micros(
        u64::try_from(micros).expect("replay frame timing exceeds the u64 microsecond range"),
    )
}

/// Attach the host snapshot's exact embedded Spellforge package before the
/// normal immutable-asset compatibility preflight runs.
///
/// Peers deliberately do not need a second local copy of a custom-mission
/// archive: the versioned package bytes are authoritative engine state and
/// are already covered by the snapshot hash. The gameplay setting remains a
/// local opt-out, so a peer that disabled Spellforge rejects the session
/// instead of silently executing downloaded mission code.
fn attach_snapshot_spellforge_runtime(
    snapshot: &Engine,
    assets: &mut Arc<LevelAssets>,
    spellforge_enabled: impl FnOnce() -> Result<bool, String>,
) -> Result<(), String> {
    let Some(package) = snapshot.spellforge_package() else {
        return Ok(());
    };
    if assets.attachments.spellforge_runtime.is_some() {
        return Ok(());
    }
    if !spellforge_enabled()? {
        return Err(format!(
            "host snapshot requires Spellforge package {}, but Spellforge missions are disabled in Gameplay settings",
            robin_engine::spellforge::hex_hash(&package.sha256)
        ));
    }

    let runtime: Arc<dyn SpellforgeRuntime> = Arc::new(
        robin_spellforge::SpellforgeRuntime51::new(package.as_ref().clone())
            .map_err(|error| format!("host package validation failed: {error}"))?,
    );
    runtime.set_name_bindings(assets.scripts.names.as_ref().clone());
    Arc::make_mut(assets).attachments.spellforge_runtime = Some(runtime);
    Ok(())
}

/// Drain pending wire events from the multiplayer transport into current
/// frame inputs and apply any required network state corrections.
///
/// Also folds `AssignedLocalSeat` events (late seat-assignment
/// races) into `host.transport.local_seat()` and logs other diagnostic events.
/// Native and browser disconnects remain synchronized only while their real
/// transport reconnect loops are active. Both abandon the old prediction
/// future and wait for an authoritative replacement snapshot.
pub(super) fn drain_net_inputs(
    host: &mut Host,
    manager: &mut engine_manager_api::EngineManager,
    current_frame: u32,
    network: &mut super::runtime::reconciliation::NetworkReconciliation,
    assets: &mut Arc<LevelAssets>,
    rewind_buffer: &mut RewindBuffer,
) -> Result<NetDrainResult, MultiplayerSessionError> {
    if host.transport.net().is_none() {
        // Not in a session — drain anything sitting in pending and
        // return.  Pending should be empty in single-player but is
        // safe to flush.
        return Ok(NetDrainResult {
            inputs: network.take_inputs(TimelineFrame::from_wire(current_frame)),
            rewrote_sim_state: false,
            admission_events: Vec::new(),
            pause_simulation: false,
            latest_host_clock_sample: None,
            rollback: None,
            adopted_frame: None,
        });
    }

    // 1. Drain transport into "future" and "late" buckets.
    let mut drain = NetDrain {
        host,
        manager,
        network,
        assets,
        rewind_buffer,
        late_inputs: Vec::new(),
        rewrote_sim_state: false,
        admission_events: Vec::new(),
        latest_host_clock_sample: None,
        rollback_telemetry: None,
        effective_frame: current_frame,
    };
    loop {
        let event = match drain
            .host
            .transport
            .net()
            .expect("session channel remains installed during event drain")
            .try_recv_event()
        {
            Ok(event) => event,
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err(SessionProtocolFailure::TransportClosed.into());
            }
        };
        drain.handle_event(event)?;
    }

    // 2. Late-input rollback.  Splice every late input into the
    //    rewind buffer's command log at its target frame, then
    //    reconstruct the engine state at `sim_frame` once.  Multiple
    //    splices share one rewind because `rewind_to` replays from
    //    snapshot through the entire log.
    if !drain.late_inputs.is_empty() {
        drain.rollback_late_inputs()?;
    }

    // 3. Return inputs scheduled for this frame.  The caller applies
    //    them to the live engine and folds them into `frame_cmds` so
    //    the recorder + rewind buffer capture them.
    let NetDrain {
        network,
        rewrote_sim_state,
        admission_events,
        latest_host_clock_sample,
        rollback_telemetry,
        effective_frame,
        ..
    } = drain;
    let mut due_inputs = network.take_inputs(TimelineFrame::from_wire(effective_frame));
    canonicalize_player_input_order(&mut due_inputs);

    Ok(NetDrainResult {
        inputs: due_inputs,
        rewrote_sim_state,
        admission_events,
        pause_simulation: false,
        latest_host_clock_sample,
        rollback: rollback_telemetry,
        adopted_frame: (effective_frame != current_frame).then_some(effective_frame),
    })
}

/// One [`drain_net_inputs`] pass inside an admitted session: the borrowed
/// simulation owners plus the accumulators its phases share. Every method
/// runs statements in the order the single inline function ran them; an
/// `Err` return ends the drain at the same point.
///
/// Not serde: a call-scoped bundle of borrowed process resources.
struct NetDrain<'a> {
    host: &'a mut Host,
    manager: &'a mut engine_manager_api::EngineManager,
    network: &'a mut super::runtime::reconciliation::NetworkReconciliation,
    assets: &'a mut Arc<LevelAssets>,
    rewind_buffer: &'a mut RewindBuffer,
    late_inputs: Vec<(u32, PlayerInput)>,
    rewrote_sim_state: bool,
    admission_events: Vec<MultiplayerAdmissionEvent>,
    latest_host_clock_sample: Option<(u32, u32)>,
    rollback_telemetry: Option<MultiplayerRollbackTelemetry>,
    /// Local timeline cursor; snapshot adoption and `BeginSim` move it.
    effective_frame: u32,
}

/// Seat and session identity used to label a pinned diagnostic bundle.
fn session_identity(host: &Host) -> (Option<u8>, Option<String>) {
    let Some(net) = host.transport.net() else {
        return (None, None);
    };
    let seat = Some(host.transport.local_seat().0);
    // Hex, not `Debug`: the same string is the diagnostics bundle's file stem.
    let session_id = net
        .session_id()
        .ok()
        .map(|id| robin_engine::spellforge::hex_hash(&id.0));
    (seat, session_id)
}

impl NetDrain<'_> {
    /// Phase 1: fold one drained transport event.
    fn handle_event(
        &mut self,
        event: crate::multiplayer::NetEvent,
    ) -> Result<(), MultiplayerSessionError> {
        use crate::multiplayer::NetEvent;

        match event {
            NetEvent::Latency { from, nonce, reply } => {
                if reply {
                    if self.host.frontend.pending_pings.get(&from.0) == Some(&nonce) {
                        let now = crate::window::process_uptime_ms();
                        self.host
                            .frontend
                            .peer_rtt
                            .insert(from.0, (now.wrapping_sub(nonce), now));
                        self.host.frontend.pending_pings.remove(&from.0);
                    }
                } else if let Some(net) = self.host.transport.net()
                    && let Err(error) =
                        net.outgoing
                            .try_send(robin_engine::multiplayer::NetOutbound::Latency {
                                to: from,
                                nonce,
                                reply: true,
                            })
                {
                    tracing::warn!(%error, "latency reply failed");
                }
            }
            NetEvent::Input {
                server_frame,
                origin_frame,
                target_frame,
                input,
            } => {
                if self.host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
                    && self.host.transport.reconnecting()
                {
                    // The replacement snapshot is already published. Events
                    // queued before the outbound disconnect must not mutate
                    // it through either a late rollback or a future command.
                    tracing::warn!(
                        target_frame,
                        origin_frame,
                        "multiplayer: discarded input from abandoned host prediction during snapshot resynchronization"
                    );
                    return Ok(());
                }
                match &input.command {
                    PlayerCommand::ConnectSeat { nickname, .. } => {
                        self.host
                            .frontend
                            .diagnostics_mut()
                            .queue_console_output(format!("{nickname} connected"));
                        crate::observability::event(
                            crate::observability::EventKind::SeatConnected,
                            format!("multiplayer: seat connected: {nickname}"),
                        )
                        .seat(input.player_id)
                        .frame(target_frame)
                        .field("nickname", nickname.clone())
                        .field("role", "peer")
                        .record();
                    }
                    PlayerCommand::DisconnectSeat { player_id } => {
                        // A leaving seat must not keep queued future commands:
                        // the server ordered every broadcast from it before
                        // this command, so none can arrive later. Late inputs
                        // are not purged - they are past-frame commands the
                        // seat legitimately authored while present, and the
                        // rollback below still owes them to the journal.
                        self.network.discard_seat_inputs(*player_id);
                        self.host.frontend.remote_cursors.forget(*player_id);
                        let name = self
                            .manager
                            .engine
                            .seat(*player_id)
                            .map(|s| s.nickname.clone())
                            .unwrap_or_else(|| format!("Player {}", player_id.0 + 1));
                        self.host
                            .frontend
                            .diagnostics_mut()
                            .queue_console_output(format!("{name} disconnected"));
                        crate::observability::event(
                            crate::observability::EventKind::SeatEvicted,
                            format!("multiplayer: seat evicted: {name}"),
                        )
                        .seat(*player_id)
                        .frame(target_frame)
                        .field("nickname", name)
                        .warn()
                        .record();
                    }
                    _ => {}
                }
                let effective_frame = self.effective_frame;
                if target_frame >= effective_frame {
                    if let Err(rejected) = self
                        .network
                        .queue_input(TimelineFrame::from_wire(target_frame), input)
                    {
                        // An admitted peer must not choose when this mission
                        // ends: drop the command, say exactly why, and let the
                        // per-25-frame hash comparison detect the divergence
                        // and drive the ordinary snapshot reconnect.
                        tracing::warn!(
                            %rejected,
                            frame = target_frame,
                            "multiplayer: pending input limit rejected a command"
                        );
                    }
                } else {
                    tracing::info!(
                        local_frame = effective_frame,
                        server_frame,
                        origin_frame,
                        target_frame,
                        late_by = effective_frame.saturating_sub(target_frame),
                        local_minus_server = effective_frame as i64 - server_frame as i64,
                        local_minus_origin = effective_frame as i64 - origin_frame as i64,
                        "multiplayer late input received"
                    );
                    self.late_inputs.push((target_frame, input));
                }
            }
            NetEvent::AssignedLocalSeat(seat) => {
                crate::observability::event(
                    crate::observability::EventKind::SeatAssigned,
                    format!("multiplayer: local seat assigned (late): {}", seat.0),
                )
                .seat(seat)
                .field("source", "late")
                .record();
                self.host.transport.confirm_local_seat(seat);
            }
            NetEvent::Note(s) => self.host.frontend.diagnostics_mut().queue_console_output(s),
            NetEvent::Disconnected => {
                self.host
                    .frontend
                    .diagnostics_mut()
                    .queue_console_output("Disconnected; reconnecting…".into());
                crate::observability::event(
                    crate::observability::EventKind::TransportDisconnected,
                    "multiplayer: peer disconnected — transport will auto-reconnect; \
                     simulation is held until an authoritative snapshot arrives",
                )
                .seat(self.host.transport.local_seat())
                .warn()
                .record();
                self.host.transport.await_authoritative_snapshot();
                self.admission_events
                    .push(MultiplayerAdmissionEvent::Disconnected);
                // Everything derived from the disconnected process's future
                // is invalid. Events already drained from that generation
                // occur before Disconnected and are removed here; events from
                // the replacement stream arrive afterward.
                self.late_inputs.clear();
                self.network.abandon_prediction();
                *self.rewind_buffer = RewindBuffer::new();
                self.latest_host_clock_sample = None;
                self.rewrote_sim_state = true;
            }
            NetEvent::Reconnected => {
                self.host
                    .frontend
                    .diagnostics_mut()
                    .queue_console_output("Reconnected; synchronizing game…".into());
                crate::observability::event(
                    crate::observability::EventKind::TransportReconnected,
                    "multiplayer: transport reconnected; awaiting host snapshot",
                )
                .seat(self.host.transport.local_seat())
                .field("source", "reconnect")
                .record();
                self.host
                    .transport
                    .net()
                    .expect("reconnected transport retains channels")
                    .resend_pending_modal_proposals()
                    .map_err(|error| {
                        channel_failure("failed to recover modal acknowledgements", error)
                    })?;
            }
            NetEvent::MissionConfig {
                mission_id,
                rng_seed,
                sim_config,
                speech_timing_locale,
            } => {
                // Welcome is awaited before Engine construction; retain the
                // event copy for diagnostics and reconnect validation.
                let unchanged = self.host.transport.mission_id() == Some(mission_id.as_str())
                    && self.host.transport.mission_seed() == Some(rng_seed)
                    && self.host.transport.mission_sim_config() == Some(sim_config)
                    && self.host.transport.speech_timing_locale()
                        == speech_timing_locale.as_deref();
                if !unchanged {
                    // A reconnect after the campaign moved to another mission
                    // names that mission; the full snapshot replaces the
                    // engine, so adopt it. Anything else is a real mismatch.
                    if self.host.transport.reconnecting() {
                        self.host.transport.adopt_reconnected_mission_config(
                            mission_id,
                            rng_seed,
                            sim_config,
                            speech_timing_locale,
                        );
                    } else {
                        return Err(SessionProtocolFailure::MissionConfigChanged.into());
                    }
                }
            }
            NetEvent::ContentOffer(offer) => {
                return Err(SessionProtocolFailure::LateContentOffer {
                    full_mod_sha256: offer.full_mod_sha256,
                }
                .into());
            }
            NetEvent::ContentChunk(robin_engine::multiplayer::ContentChunk {
                full_mod_sha256,
                offset,
                ..
            }) => {
                return Err(SessionProtocolFailure::LateContentChunk {
                    full_mod_sha256,
                    offset,
                }
                .into());
            }
            NetEvent::Fatal(fatal) => {
                let (seat, session_id) = session_identity(self.host);
                crate::multiplayer::diagnostics::record_session_failure(
                    &fatal.to_string(),
                    None,
                    seat,
                    session_id,
                );
                return Err(SessionProtocolFailure::TransportFatal(fatal).into());
            }
            NetEvent::InitialSnapshot {
                frame,
                engine_bytes,
                state_hash,
            } => self.on_initial_snapshot(frame, engine_bytes, state_hash)?,
            NetEvent::PeerStateHash(robin_engine::multiplayer::StateHashReport {
                frame,
                hash,
                clock_frame,
                ms_until_next_frame,
            }) => {
                if let Some(hash) = hash {
                    self.network.admit_remote_hash(frame, hash);
                }
                if let (Some(clock_frame), Some(ms_until_next_frame)) =
                    (clock_frame, ms_until_next_frame)
                {
                    self.latest_host_clock_sample = Some((clock_frame, ms_until_next_frame));
                }
            }
            NetEvent::BeginSim {
                frame,
                start_epoch_ms,
            } => {
                if let Some(transition) = self.host.transport.pending_snapshot_transition() {
                    // Only a transition that is still live may hold the start
                    // barrier, and only the barrier that belongs to the mission
                    // the transition is about to replace. A prepare whose commit
                    // can never arrive is dropped at its transport-generation
                    // boundary (`HostTransport::await_authoritative_snapshot`),
                    // so this line names a real hold rather than the #43
                    // deadlock. It is never silent and never unbounded: the
                    // transition expires on its own budget.
                    tracing::warn!(
                        frame,
                        transition = ?transition.0,
                        payload = ?transition.1,
                        "multiplayer: holding BeginSim for a prepared snapshot transition"
                    );
                    return Ok(());
                }
                if self.host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
                    && frame != self.effective_frame
                {
                    return Err(SessionProtocolFailure::HostBeginFrame {
                        announced: frame,
                        host: self.effective_frame,
                    }
                    .into());
                }
                self.host.transport.begin_simulation();
                crate::observability::event(
                    crate::observability::EventKind::BarrierReleased,
                    format!("multiplayer: begin-sim barrier released at frame {frame}"),
                )
                .frame(frame)
                .field("start_epoch_ms", start_epoch_ms)
                .record();
                if self.effective_frame != frame {
                    self.effective_frame = frame;
                    let adopted = TimelineFrame::from_wire(frame);
                    self.network.adopt_snapshot(adopted, false);
                    self.rewind_buffer.clear_recent_checkpoints();
                    self.rewrote_sim_state = true;
                }
                self.admission_events
                    .push(MultiplayerAdmissionEvent::BeginSim {
                        frame,
                        start_epoch_ms,
                    });
            }
            NetEvent::PrepareSnapshotTransition { id, payload } => {
                if let Err(error) = self.on_prepare_snapshot_transition(id, payload) {
                    crate::observability::event(
                        crate::observability::EventKind::TransitionAborted,
                        format!("multiplayer: snapshot transition refused: {error}"),
                    )
                    .seat(self.host.transport.local_seat())
                    .field("id", id)
                    .field("reason", error.to_string())
                    .error()
                    .record();
                    return Err(error);
                }
            }
            NetEvent::CommitSnapshotTransition { id } => {
                self.host
                    .transport
                    .commit_snapshot_transition(id)
                    .map_err(SessionProtocolFailure::TransitionCommit)?;
                // The server resets its ready barrier for the replacement
                // mission on this commit. The host's admission must expect the
                // next BeginSim instead of running the old generation's
                // barrier, or the announcement is an ordering violation.
                if self.host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
                {
                    self.admission_events
                        .push(MultiplayerAdmissionEvent::SnapshotTransitionCommitted);
                }
            }
            NetEvent::TeammateCursor { seat, state } => {
                // Presentation-only: never touch simulation, input, or rollback.
                self.host.frontend.remote_cursors.ingest(
                    u64::from(crate::window::process_uptime_ms()),
                    seat,
                    state,
                );
            }
            NetEvent::CoopPauseDecision(decision) => {
                // The host alone authored this toggle. Reuse the ordinary input
                // path so every seat commits it at the exact frame with the same
                // rollback/late handling, tagged host so the engine's authority
                // check accepts it on peers. A decision already applied locally
                // (or retransmitted after reconnect) is a no-op.
                let (_, _, applied_id) = self.manager.engine.coop_pause_state();
                if applied_id == decision.decision_id {
                    tracing::debug!(
                        decision_id = decision.decision_id,
                        "coop-pause decision already committed; ignoring duplicate"
                    );
                    return Ok(());
                }
                tracing::info!(
                    decision_id = decision.decision_id,
                    frame = decision.frame,
                    paused = decision.paused,
                    "multiplayer: adopting host cooperative-pause decision"
                );
                let adopted = self.handle_event(NetEvent::Input {
                    server_frame: decision.frame,
                    origin_frame: decision.frame,
                    target_frame: decision.frame,
                    input: PlayerInput::host(PlayerCommand::SetCoopPause {
                        paused: decision.paused,
                        frame: decision.frame,
                        decision_id: decision.decision_id,
                    }),
                });
                if adopted.is_ok() {
                    // The host's barrier waits for this exact nonce and frame;
                    // without it every pause would evict all peers at deadline.
                    let net = self
                        .host
                        .transport
                        .net()
                        .expect("admitted session retains its channels");
                    if let Err(error) =
                        net.outgoing
                            .try_send(robin_engine::multiplayer::NetOutbound::CoopPauseAck(
                                robin_engine::multiplayer::CoopPauseAck {
                                    decision_id: decision.decision_id,
                                    frame: decision.frame,
                                },
                            ))
                    {
                        return Err(channel_failure(
                            "cooperative-pause acknowledgement queue closed",
                            error.to_string(),
                        ));
                    }
                }
                return adopted;
            }
            NetEvent::CoopPauseAck { seat, ack } => {
                // Only the host owns the barrier. A client can neither receive
                // an ack (the server never sends one to clients) nor release it.
                if self.host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST
                {
                    return Ok(());
                }
                self.host
                    .transport
                    .net()
                    .expect("admitted session retains its channels")
                    .acknowledge_coop_pause(seat, ack);
            }
            event @ (NetEvent::ModalProposal { .. }
            | NetEvent::ModalDecision { .. }
            | NetEvent::ModalProgress(_)) => {
                self.host
                    .transport
                    .net()
                    .expect("admitted session retains its channels")
                    .defer_modal_event(event)
                    .map_err(|error| {
                        channel_failure("fatal multiplayer modal routing error", error)
                    })?;
            }
        }
        Ok(())
    }

    /// Phase 1, `InitialSnapshot`: adopt (or confirm) the host's engine
    /// snapshot. Returning `Ok` early matches the inline loop's `continue`.
    fn on_initial_snapshot(
        &mut self,
        frame: u32,
        engine_bytes: Vec<u8>,
        state_hash: u64,
    ) -> Result<(), MultiplayerSessionError> {
        let effective_frame = self.effective_frame;
        let replacing_prediction_future = self.host.transport.reconnecting();
        if frame < effective_frame && !replacing_prediction_future {
            tracing::debug!(
                frame,
                local_timeline_frame = effective_frame,
                "multiplayer: ignoring stale host engine snapshot"
            );
            return Ok(());
        }
        // Frame-0 fast path: if local init already matches the
        // host, avoid replacing the just-loaded engine. If it
        // differs, adopt the host snapshot before simulation
        // begins; decoded snapshots now reattach LevelAssets
        // cleanly, so this is the same path as mid-mission
        // rejoin without advancing the frame cursor.
        if frame == 0 && effective_frame == 0 {
            return self.on_frame_zero_snapshot(
                frame,
                &engine_bytes,
                state_hash,
                replacing_prediction_future,
            );
        }

        // Mid-mission rejoin (frame > 0): atomically adopt the host's
        // snapshot after attaching immutable script/grid/sprite data
        // once from the locally loaded LevelAssets.
        match Engine::decode_native_snapshot(&engine_bytes) {
            Ok(snapshot) => {
                require_snapshot_hash(
                    "initial snapshot",
                    frame,
                    state_hash,
                    robin_engine::replay::state_hash(&snapshot),
                )?;
                let host = &*self.host;
                if let Err(error) =
                    attach_snapshot_spellforge_runtime(&snapshot, self.assets, || {
                        host.application_context().with_active_profile(|profile| {
                            profile.gameplay_config.enable_spellforge_missions
                        })
                    })
                {
                    return Err(SessionProtocolFailure::SpellforgeAttach {
                        frame,
                        detail: error,
                    }
                    .into());
                }
                match Engine::adopt_authoritative_snapshot(snapshot, self.assets.as_ref()) {
                    Ok(adopted_engine) => {
                        require_snapshot_hash(
                            "initial snapshot adoption",
                            frame,
                            state_hash,
                            robin_engine::replay::state_hash(&adopted_engine),
                        )?;
                        self.manager.engine = adopted_engine;
                        self.admission_events
                            .push(MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame });
                        let adopted_hash = robin_engine::replay::state_hash(&self.manager.engine);
                        tracing::info!(
                            frame,
                            local_timeline_frame = effective_frame,
                            bytes = engine_bytes.len(),
                            adopted_hash = format!("{adopted_hash:016x}"),
                            "multiplayer: adopting host's engine snapshot"
                        );
                        self.effective_frame = frame;
                        if self.host.transport.net().is_some() {
                            publish_ready_to_sim(&self.host.transport, frame)?;
                        }
                        *self.rewind_buffer = RewindBuffer::new();
                        self.rewind_buffer
                            .seed_initial_anchor(frame, &self.manager.engine);
                        self.network.adopt_snapshot(
                            TimelineFrame::from_wire(frame),
                            replacing_prediction_future,
                        );
                        self.rewrote_sim_state = true;
                    }
                    Err(error) => {
                        return Err(SessionProtocolFailure::SnapshotIncompatible {
                            frame,
                            source: error,
                        }
                        .into());
                    }
                }
            }
            Err(e) => {
                return Err(SessionProtocolFailure::SnapshotDecode { frame, detail: e }.into());
            }
        }
        Ok(())
    }

    /// Frame-0 branch of [`Self::on_initial_snapshot`].
    fn on_frame_zero_snapshot(
        &mut self,
        frame: u32,
        engine_bytes: &[u8],
        declared_hash: u64,
        replacing_prediction_future: bool,
    ) -> Result<(), MultiplayerSessionError> {
        let local_hash = robin_engine::replay::state_hash(&self.manager.engine);
        match Engine::decode_native_snapshot(engine_bytes) {
            Ok(snapshot) => {
                let snap_hash = robin_engine::replay::state_hash(&snapshot);
                require_snapshot_hash("frame-0 snapshot", frame, declared_hash, snap_hash)?;
                if local_hash == snap_hash {
                    self.admission_events
                        .push(MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame });
                    tracing::info!(
                        hash = format!("{local_hash:016x}"),
                        "multiplayer: skipping frame-0 snapshot adopt; \
                         local engine already matches host"
                    );
                    if self.host.transport.net().is_some() {
                        publish_ready_to_sim(&self.host.transport, frame)?;
                    }
                    if replacing_prediction_future {
                        *self.rewind_buffer = RewindBuffer::new();
                        self.rewind_buffer
                            .seed_initial_anchor(frame, &self.manager.engine);
                        self.network.abandon_prediction();
                        self.rewrote_sim_state = true;
                    }
                } else {
                    let host = &*self.host;
                    if let Err(error) =
                        attach_snapshot_spellforge_runtime(&snapshot, self.assets, || {
                            host.application_context().with_active_profile(|profile| {
                                profile.gameplay_config.enable_spellforge_missions
                            })
                        })
                    {
                        return Err(SessionProtocolFailure::InitialSpellforgeAttach(error).into());
                    }
                    match Engine::adopt_authoritative_snapshot(snapshot, self.assets.as_ref()) {
                        Ok(adopted) => {
                            let adopted_hash = robin_engine::replay::state_hash(&adopted);
                            require_snapshot_hash(
                                "frame-0 snapshot adoption",
                                frame,
                                declared_hash,
                                adopted_hash,
                            )?;
                            self.manager.engine = adopted;
                            self.admission_events
                                .push(MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame });
                            tracing::info!(
                                local = format!("{local_hash:016x}"),
                                snap = format!("{snap_hash:016x}"),
                                adopted = format!("{adopted_hash:016x}"),
                                "multiplayer: adopted frame-0 host snapshot after \
                                 local init diverged"
                            );
                            *self.rewind_buffer = RewindBuffer::new();
                            self.rewind_buffer
                                .seed_initial_anchor(frame, &self.manager.engine);
                            self.network.adopt_snapshot(
                                TimelineFrame::from_wire(frame),
                                replacing_prediction_future,
                            );
                            self.rewrote_sim_state = true;
                            if self.host.transport.net().is_some() {
                                publish_ready_to_sim(&self.host.transport, frame)?;
                            }
                        }
                        Err(error) => {
                            return Err(
                                SessionProtocolFailure::InitialSnapshotIncompatible(error).into()
                            );
                        }
                    }
                }
            }
            Err(e) => {
                return Err(SessionProtocolFailure::InitialSnapshotDecode(e).into());
            }
        }
        Ok(())
    }

    /// Phase 1, `PrepareSnapshotTransition`: validate the exact transition
    /// payload, park it on the transport and acknowledge it.
    fn on_prepare_snapshot_transition(
        &mut self,
        id: robin_engine::multiplayer::SnapshotTransitionId,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload,
    ) -> Result<(), MultiplayerSessionError> {
        let host = &mut *self.host;
        let assets = &*self.assets;
        let wire_bytes = payload.payload_bytes();
        require_protocol(
            host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST,
            "authoritative host received its own snapshot transition prepare",
        )?;
        require_protocol(
            id.session_id
                == host
                    .transport
                    .net()
                    .expect("admitted session retains its channels")
                    .session_id()
                    .map_err(|error| {
                        channel_failure("snapshot transition is missing session identity", error)
                    })?,
            "snapshot transition prepare belongs to another session",
        )?;
        require_protocol(
            !host.transport.has_snapshot_transition(),
            "received a second snapshot transition while one is pending",
        )?;
        let payload = match payload {
            robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id,
                save_bytes,
                state_hash,
            } => {
                let save: crate::save_file::GameSaveFile = serde_json::from_slice(&save_bytes)
                    .map_err(SessionProtocolFailure::TransitionPayload)?;
                save.validate_current_schema()
                    .map_err(SessionProtocolFailure::TransitionSchema)?;
                require_transition_hash(
                    "save transition",
                    state_hash,
                    robin_engine::replay::state_hash(&save.engine),
                )?;
                require_protocol(
                    save.header.mission_id == mission_id,
                    "snapshot transition wire mission differs from its exact payload",
                )?;
                // Do not consult the active mission's profile graph at
                // this network boundary. Once every peer commits, the
                // session exits, drops its old mount, restores the
                // exact descriptor, and only then validates/rebuilds
                // the saved profile before constructing an Engine.
                // Typed decoding preserves the received values. Property maps
                // have no canonical wire order, so re-encoding is not a valid
                // identity check for the immutable payload just validated.
                crate::host::PendingSnapshotTransitionPayload::Save {
                    load: crate::host::SnapshotSave::Remote {
                        save: Box::new(save),
                        state_hash,
                    },
                }
            }
            robin_engine::multiplayer::SnapshotTransitionPayload::CampaignExit {
                exit_code,
                engine_bytes,
                state_hash,
            } => {
                require_protocol(
                    matches!(
                        exit_code,
                        robin_engine::game_operation::GameCode::LevelInterrupted
                            | robin_engine::game_operation::GameCode::LevelSucceeded
                            | robin_engine::game_operation::GameCode::LevelFailed
                    ),
                    "campaign transition requires a mission exit",
                )?;
                let decoded = Engine::decode_native_snapshot(&engine_bytes)
                    .map_err(SessionProtocolFailure::CampaignSnapshotDecode)?;
                require_transition_hash(
                    "campaign exit transition",
                    state_hash,
                    robin_engine::replay::state_hash(&decoded),
                )?;
                let adopted = Engine::adopt_authoritative_snapshot(decoded, assets)
                    .map_err(SessionProtocolFailure::CampaignSnapshotAdopt)?;
                require_transition_hash(
                    "campaign exit adoption",
                    state_hash,
                    robin_engine::replay::state_hash(&adopted),
                )?;
                crate::host::PendingSnapshotTransitionPayload::CampaignExit {
                    exit_code,
                    engine: Some(Box::new(adopted)),
                }
            }
        };
        host.transport
            .prepare_snapshot_transition(crate::host::PendingSnapshotTransition::new(
                id, payload, wire_bytes,
            ));
        host.transport
            .net()
            .expect("prepared transition retains session")
            .acknowledge_snapshot_transition(id)
            .map_err(|error| {
                channel_failure(
                    "failed to acknowledge multiplayer snapshot transition",
                    error,
                )
            })?;
        Ok(())
    }

    /// Phase 2: late-input rollback over the collected `late_inputs`.
    fn rollback_late_inputs(&mut self) -> Result<(), MultiplayerSessionError> {
        let effective_frame = self.effective_frame;
        let host = &mut *self.host;
        let manager = &mut *self.manager;
        let network = &mut *self.network;
        let assets = &*self.assets;
        let rewind_buffer = &mut *self.rewind_buffer;
        // Whether the live driver resolves pending speech into sound
        // boundaries at all. Without a mixer it never queues one, so the
        // reconstruction below must not invent one either.
        let resolves_live_sound = host.audio.sound.is_ready();
        let mut late_inputs = std::mem::take(&mut self.late_inputs);
        // H38/H41: a replicated command can arrive one frame late while another
        // input for the same target frame is still a pending future input (it
        // arrived while that frame was still in the local future). The rewind
        // reconstructs the target frame from the command log, which does not yet
        // contain the queued input, so the reconstructed journal is incomplete
        // and the two seats diverge at the next hash boundary. Drain those
        // pending inputs and fold them into the same splice/reconstruct batch so
        // the journal is whole before reconstruction.
        let late_target_frames: Vec<u32> = late_inputs.iter().map(|(frame, _)| *frame).collect();
        for frame in late_target_frames {
            late_inputs.extend(
                network
                    .take_inputs(TimelineFrame::from_wire(frame))
                    .into_iter()
                    .map(|input| (frame, input)),
            );
        }
        let mut indexed: Vec<(usize, (u32, PlayerInput))> =
            late_inputs.drain(..).enumerate().collect();
        indexed.sort_by(|(a_idx, (a_frame, a_input)), (b_idx, (b_frame, b_input))| {
            a_frame
                .cmp(b_frame)
                .then_with(|| a_input.player_id.0.cmp(&b_input.player_id.0))
                .then_with(|| a_idx.cmp(b_idx))
        });
        late_inputs.extend(indexed.into_iter().map(|(_, input)| input));

        let mut needs_rewind = false;
        let local_is_peer =
            host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST;
        let mut local_reconnect_reason = None;
        let mut host_reconnect_reason = None;
        let mut earliest = u32::MAX;
        let mut late_input_count = 0usize;
        for (frame, input) in late_inputs {
            if rewind_buffer.splice_late_input(frame, input.clone()) {
                needs_rewind = true;
                earliest = earliest.min(frame);
                late_input_count += 1;
            } else {
                let reason = format!(
                    "input for frame {frame} arrived after rollback horizon {} at local frame {effective_frame}",
                    rewind_buffer.oldest_cmd_frame()
                );
                tracing::error!(
                    target_frame = frame,
                    oldest = rewind_buffer.oldest_cmd_frame(),
                    effective_frame,
                    player_id = input.player_id.0,
                    "multiplayer: late input below rewind horizon — requiring a full snapshot reconnect"
                );
                if local_is_peer {
                    local_reconnect_reason.get_or_insert(reason);
                } else {
                    assert_ne!(
                        input.player_id,
                        robin_engine::player_command::PlayerId::HOST,
                        "host-authored input fell below the authoritative host rollback horizon"
                    );
                    // The server already broadcast this input before the game
                    // loop discovered that its target predates the host's
                    // horizon. Defer the reconnect request until any other
                    // viable late inputs in this batch have been reconstructed
                    // and the replacement snapshot cache is current.
                    host_reconnect_reason.get_or_insert(reason);
                }
            }
        }
        if let Some(reason) = local_reconnect_reason {
            host.transport
                .net()
                .expect("admitted session retains its channels")
                .reconnect_for_snapshot(host.transport.local_seat(), reason.clone())
                .map_err(|error| {
                    channel_failure("failed to request multiplayer snapshot reconnect", error)
                })?;
            host.transport.await_authoritative_snapshot();
            network.discard_pending_inputs();
            self.admission_events
                .push(MultiplayerAdmissionEvent::Disconnected);
            tracing::warn!(
                %reason,
                "multiplayer: client suspended until complete disconnect/reconnect and host snapshot adoption"
            );
            // Any successful splices above belong to the abandoned local
            // future. The reconnect snapshot replaces both engine state and
            // reconstruction history before simulation is released again.
            needs_rewind = false;
        }
        if needs_rewind {
            let rollback_start = web_time::Instant::now();
            let mut reconstructed_stories = Vec::new();
            if let Some((new_engine, mut telemetry)) = rewind_from_recent_timeline_history(
                effective_frame,
                assets,
                rewind_buffer,
                earliest,
                late_input_count,
                &mut reconstructed_stories,
                resolves_live_sound,
            ) {
                telemetry.total = rollback_start.elapsed();
                tracing::info!(
                    path = telemetry.path,
                    earliest_frame = telemetry.earliest_frame,
                    target_frame = telemetry.target_frame,
                    replayed_frames = telemetry.replayed_frames,
                    late_inputs = telemetry.late_input_count,
                    total_us = telemetry.total.as_micros(),
                    restore_us = telemetry.restore.as_micros(),
                    replay_us = telemetry.replay.as_micros(),
                    replay_remember_us = telemetry.replay_remember.as_micros(),
                    replay_command_lookup_us = telemetry.replay_command_lookup.as_micros(),
                    replay_apply_us = telemetry.replay_apply.as_micros(),
                    replay_tick_us = telemetry.replay_tick.as_micros(),
                    "multiplayer rollback timing"
                );
                manager.engine = new_engine;
                self.rollback_telemetry = Some(telemetry);
                self.rewrote_sim_state = true;
            } else if let Some(new_engine) = {
                reconstructed_stories.clear();
                rewind_buffer.rewind_to_corrected_observe(
                    assets,
                    effective_frame,
                    |engine, frame| {
                        super::tick::reconstruct_live_sound_boundary(
                            engine,
                            assets,
                            frame,
                            resolves_live_sound,
                        )
                    },
                    |frame, output| {
                        collect_reconstructed_stories(frame, output, &mut reconstructed_stories);
                    },
                )
            } {
                let telemetry = MultiplayerRollbackTelemetry {
                    path: "rewind-buffer",
                    earliest_frame: earliest,
                    target_frame: effective_frame,
                    late_input_count,
                    replayed_frames: effective_frame.saturating_sub(earliest),
                    total: rollback_start.elapsed(),
                    restore: Duration::ZERO,
                    replay: Duration::ZERO,
                    replay_remember: Duration::ZERO,
                    replay_command_lookup: Duration::ZERO,
                    replay_apply: Duration::ZERO,
                    replay_tick: Duration::ZERO,
                };
                tracing::info!(
                    path = telemetry.path,
                    earliest_frame = telemetry.earliest_frame,
                    target_frame = telemetry.target_frame,
                    replayed_frames = telemetry.replayed_frames,
                    late_inputs = telemetry.late_input_count,
                    total_us = telemetry.total.as_micros(),
                    "multiplayer rollback timing"
                );
                manager.engine = new_engine;
                rewind_buffer.truncate_recent_after(earliest);
                self.rollback_telemetry = Some(telemetry);
                self.rewrote_sim_state = true;
            } else {
                let reason = format!(
                    "multiplayer rollback failed: accepted {late_input_count} late input(s) from frame {earliest}, but retained history cannot reconstruct frame {effective_frame}"
                );
                if !local_is_peer {
                    return Err(channel_failure("authoritative rollback failed", reason));
                }
                // Late commands can invalidate facts sampled from a client's
                // abandoned prediction. Keep the live engine untouched and
                // recover from the host instead of crashing during replay.
                host.transport
                    .net()
                    .expect("rollback retains its session")
                    .reconnect_for_snapshot(host.transport.local_seat(), reason.clone())
                    .map_err(|error| {
                        channel_failure("failed to request rollback recovery", error)
                    })?;
                host.transport.await_authoritative_snapshot();
                network.discard_pending_inputs();
                self.admission_events
                    .push(MultiplayerAdmissionEvent::Disconnected);
                tracing::warn!(%reason, "multiplayer: waiting for authoritative rollback recovery");
                return Ok(());
            }
            if !local_is_peer {
                let admission = host
                    .transport
                    .net()
                    .expect("rollback retains the authoritative session")
                    .modal_effect_admission();
                let recovered = admission
                    .reconcile_frames(earliest, effective_frame, &reconstructed_stories)
                    .map_err(|error| {
                        channel_failure("story rollback reconciliation failed", error)
                    })?;
                // Identities are already reserved by reconciliation. This queue
                // is only the session's next presentation projection.
                host.effects.modals.extend(recovered);
            }
        }
        if let Some(reason) = host_reconnect_reason
            && !host.transport.reconnecting()
        {
            // An earlier ingress batch may already have reset the barrier.
            // Queued obsolete inputs from that abandoned prediction must not
            // start another generation while replacement peers are joining.
            self.admission_events
                .push(MultiplayerAdmissionEvent::HostResynchronizing {
                    frame: effective_frame,
                });
            host.transport
                .net()
                .expect("admitted session retains its channels")
                .set_initial_snapshot(effective_frame, &manager.engine);
            host.transport
                .net()
                .expect("admitted session retains its channels")
                .reconnect_all_for_snapshot(reason)
                .map_err(|error| {
                    channel_failure("failed to require multiplayer snapshot reconnect", error)
                })?;
            // ReconnectAll resets host readiness as well as peer readiness.
            // Publish this exact held boundary into the replacement barrier.
            publish_ready_to_sim(&host.transport, effective_frame)?;
            host.transport.await_authoritative_snapshot();
            network.discard_pending_inputs();
        }
        Ok(())
    }
}

/// Drain one deterministic multiplayer ingress boundary and fold its
/// process-side effects into the timeline owner. The caller remains
/// responsible for applying returned inputs and recording them in its own
/// frame, so graphical and true-headless drivers keep their distinct input
/// contracts without duplicating admission state.
pub(super) fn drain_mission_network(
    timeline: &mut super::runtime::TimelineRuntime,
    host: &mut Host,
    manager: &mut engine_manager_api::EngineManager,
    assets: &mut Arc<LevelAssets>,
    checkpoint_always: bool,
    now_epoch_ms: u64,
) -> Result<NetDrainResult, MultiplayerSessionError> {
    let current_frame = timeline.frame_number();
    if let Some(net) = host.transport.net() {
        net.publish_frame(current_frame);
    }
    let mut drain = timeline.drain_network_inputs(host, manager, assets)?;
    if let Some(rollback) = drain.rollback.clone() {
        timeline
            .network_mut()
            .invalidate_after(rollback.earliest_frame);
        timeline.multiplayer_mut().record_rollback(rollback);
    } else if drain.rewrote_sim_state {
        timeline.network_mut().clear_local_hashes();
    }
    timeline.apply_multiplayer_admission_events(&drain.admission_events)?;
    if let Some(frame) = drain.adopted_frame {
        timeline.adopt_frame(super::runtime::TimelineFrame::from_wire(frame));
    }

    let local_is_peer = host.transport.net().is_some()
        && host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST;
    if local_is_peer {
        for event in &drain.admission_events {
            if let MultiplayerAdmissionEvent::BeginSim {
                frame,
                start_epoch_ms,
            } = event
            {
                timeline
                    .multiplayer_mut()
                    .timing_mut()
                    .accept_start_schedule(
                        *frame,
                        *start_epoch_ms,
                        now_epoch_ms,
                        crate::window::process_uptime_ms(),
                    );
            }
        }
    }
    if local_is_peer
        && let Some((clock_frame, ms_until_next_frame)) = drain.latest_host_clock_sample
    {
        let local_frame = timeline.frame_number();
        timeline.multiplayer_mut().accept_host_frame_schedule(
            clock_frame,
            ms_until_next_frame,
            local_frame,
        );
    }

    // A prepared transition belongs to one transport generation and one payload
    // budget. A peer still holding one past that budget is waiting for a commit
    // that will never arrive, so fail the session by name here instead of
    // letting the admission watchdog discover the stall two budgets later. The
    // host is excluded: its prepared payload is what its peers are acknowledging,
    // and the server-side eviction deadline already bounds that wait.
    if local_is_peer
        && let Some(expired) = host
            .transport
            .expire_snapshot_transition(web_time::Instant::now())
    {
        let (seat, session_id) = session_identity(host);
        let error: MultiplayerSessionError = SessionProtocolFailure::TransitionExpired {
            id: expired.id,
            age_ms: expired.age_ms,
            budget_ms: expired.budget_ms,
        }
        .into();
        crate::multiplayer::diagnostics::record_session_failure(
            &error.to_string(),
            Some(timeline.multiplayer().admission().label()),
            seat,
            session_id,
        );
        return Err(error);
    }

    let admission_pause = match timeline
        .multiplayer_mut()
        .admission_paused(now_epoch_ms, crate::window::process_uptime_ms())
    {
        Ok(paused) => paused,
        Err(error) => {
            let (seat, session_id) = session_identity(host);
            crate::multiplayer::diagnostics::record_session_failure(
                &error.to_string(),
                Some(timeline.multiplayer().admission().label()),
                seat,
                session_id,
            );
            return Err(error);
        }
    };
    let mut clock_pause = false;
    if local_is_peer && !admission_pause {
        if let Some(deadline_ms) = timeline
            .multiplayer()
            .timing()
            .deadline_ms(timeline.frame_number())
        {
            let now_ms = crate::window::process_uptime_ms();
            let until_frame_ms = deadline_ms - i64::from(now_ms);
            let prediction_limit_reached = timeline
                .multiplayer()
                .timing()
                .prediction_limit_reached(timeline.frame_number());
            if until_frame_ms > 0 || prediction_limit_reached {
                clock_pause = true;
                if timeline
                    .multiplayer_mut()
                    .timing_mut()
                    .clock_ahead_log_due(now_ms)
                {
                    tracing::info!(
                        scheduled_frame = timeline.multiplayer().timing().schedule_frame(),
                        local_frame = timeline.frame_number(),
                        until_frame_ms,
                        prediction_limit_reached,
                        "multiplayer: waiting for host frame schedule"
                    );
                }
            }
        } else {
            clock_pause = true;
        }
    }
    drain.pause_simulation = admission_pause || host.transport.reconnecting() || clock_pause;
    if let Some(net) = host.transport.net() {
        // Publish an adopted snapshot's cursor before permitting its first input.
        net.publish_frame(timeline.frame_number());
        // Host-only: bound the cooperative-pause acknowledgement wait. A seat
        // that never confirms the pause boundary is evicted and the session
        // auto-resumes with a fresh host decision, so one frozen peer cannot
        // halt every seat indefinitely.
        if host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST
            && let robin_engine::multiplayer::PauseBarrierOutcome::TimedOut { evicted, resume } =
                net.tick_coop_pause_barrier(
                    u64::from(crate::window::process_uptime_ms()),
                    timeline.frame_number(),
                )
        {
            tracing::warn!(
                ?evicted,
                frame = resume.frame,
                "multiplayer: coop-pause barrier expired; evicting and auto-resuming"
            );
            for seat in &evicted {
                let _ = net.outgoing.try_send(
                    robin_engine::multiplayer::NetOutbound::ReconnectForSnapshot {
                        player_id: *seat,
                        reason: "cooperative pause barrier expired".into(),
                    },
                );
            }
            // The host is authoritative: it commits the resume into
            // its own gate at this exact frame and broadcasts the same
            // decision to peers, which adopt it via the command stream.
            manager.engine.commit_coop_pause(resume);
            let _ =
                net.outgoing
                    .try_send(robin_engine::multiplayer::NetOutbound::CoopPauseDecision(
                        resume,
                    ));
        }
        net.service_modal_session(
            host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST,
            u64::from(crate::window::process_uptime_ms()),
            &mut record_modal_expiry,
        )
        .map_err(|error| channel_failure("modal session control failed", error))?;
        if host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST {
            let announced = net
                .take_ready_story_announcements(timeline.frame_number())
                .map_err(|error| channel_failure("story modal admission failed", error))?;
            for kind in announced {
                tracing::info!(
                    ?kind,
                    local_frame = timeline.frame_number(),
                    "multiplayer: opening host-announced story modal"
                );
                host.effects.modals.push(kind);
            }
        }
        let story_pending = net.story_barrier_pending();
        if local_is_peer && story_pending {
            let frame = timeline.frame_number();
            timeline
                .multiplayer_mut()
                .timing_mut()
                .hold_story_clock(frame, crate::window::process_uptime_ms());
        }
        drain.pause_simulation |= story_pending;
        // A synchronized start holds the simulation, not the player's
        // intent: the Sherwood HUD is interactive while the start gate
        // opens, so commands posted in that window are held and sent the
        // moment admission opens. Every pre-start host phase is such a
        // window (deploy commands arrive while the host waits for BeginSim),
        // while a reconnect is not: its commands stay dropped.
        let reconnecting = host.transport.reconnecting();
        net.set_defer_inputs(
            timeline.multiplayer().admission().holds_start_commands() && !reconnecting,
        );
        net.set_gameplay_input_enabled(!admission_pause && !reconnecting);
    }

    if host.transport.net().is_some() && (checkpoint_always || drain.rewrote_sim_state) {
        let frame = timeline.frame_number();
        timeline
            .history_mut()
            .checkpoint_recent(frame, &manager.engine);
    }
    Ok(drain)
}

fn collect_reconstructed_stories(
    frame: u32,
    output: &robin_engine::engine::SimulationFrameOutput,
    collected: &mut Vec<(u32, Vec<robin_engine::player_command::ModalKind>)>,
) {
    let kinds: Vec<_> = [&output.events, &output.post_boundary_events]
        .into_iter()
        .chain(output.post_initialize_events.iter())
        .flat_map(|effects| effects.modals.iter())
        .filter(|kind| robin_engine::multiplayer::is_shared_story_modal(kind))
        .cloned()
        .collect();
    if !kinds.is_empty() {
        collected.push((frame, kinds));
    }
}

fn rewind_from_recent_timeline_history(
    target_frame: u32,
    assets: &LevelAssets,
    rewind_buffer: &mut RewindBuffer,
    start_frame: u32,
    late_input_count: usize,
    reconstructed_stories: &mut Vec<(u32, Vec<robin_engine::player_command::ModalKind>)>,
    resolves_live_sound: bool,
) -> Option<(Engine, MultiplayerRollbackTelemetry)> {
    let restore_start = web_time::Instant::now();
    let mut snapshot = rewind_buffer.restore_recent(assets, start_frame, RestorePolicy::Exact)?;
    let restore = restore_start.elapsed();

    // Rebuild corrected checkpoints transactionally. A missing command (or
    // any future fallible replay input) must leave the last known-good recent
    // history available to a fallback path rather than publishing a partial
    // reconstruction.
    let mut corrected_history = rewind_buffer.recent_checkpoints().clone();
    corrected_history.truncate_after(start_frame);
    let mut corrected_frames = Vec::new();
    let mut replay_remember = Duration::ZERO;
    let mut replay_command_lookup = Duration::ZERO;
    let mut replay_apply = Duration::ZERO;
    let mut replay_tick = Duration::ZERO;
    let replay_start = web_time::Instant::now();
    while snapshot.frame < target_frame {
        let remember_start = web_time::Instant::now();
        corrected_history.remember(snapshot.clone());
        replay_remember += remember_start.elapsed();
        let command_lookup_start = web_time::Instant::now();
        let boundary = snapshot.frame;
        let (replayed_frame, corrected) =
            rewind_buffer.reconstruct_frame(&mut snapshot, assets, |engine, frame| {
                super::tick::reconstruct_live_sound_boundary(
                    engine,
                    assets,
                    frame,
                    resolves_live_sound,
                )
            })?;
        corrected_frames.push(corrected);
        replay_command_lookup +=
            command_lookup_start
                .elapsed()
                .saturating_sub(duration_from_micros(
                    replayed_frame.timing.apply_us + replayed_frame.timing.tick_us,
                ));
        replay_apply += duration_from_micros(replayed_frame.timing.apply_us);
        replay_tick += duration_from_micros(replayed_frame.timing.tick_us);
        collect_reconstructed_stories(boundary, &replayed_frame.output, reconstructed_stories);
    }
    let remember_start = web_time::Instant::now();
    corrected_history.remember(snapshot.clone());
    replay_remember += remember_start.elapsed();
    let replay = replay_start.elapsed();
    rewind_buffer.publish_reconstructed_frames(corrected_frames);
    rewind_buffer.replace_recent_checkpoints(corrected_history);

    Some((
        snapshot.engine,
        MultiplayerRollbackTelemetry {
            path: "recent-timeline-history",
            earliest_frame: start_frame,
            target_frame,
            late_input_count,
            replayed_frames: target_frame.saturating_sub(start_frame),
            total: Duration::ZERO,
            restore,
            replay,
            replay_remember,
            replay_command_lookup,
            replay_apply,
            replay_tick,
        },
    ))
}

/// Initialise the multiplayer transport based on `--server` /
/// `--connect` / `--mp-nickname` CLI flags.  Populates
/// [`Host::net`] and [`Host::local_seat`] when active; no-op when
/// neither flag was given.
///
/// On `--server`: starts the listener thread with this process at
/// seat 0 ([`PlayerId::HOST`]).
/// On `--connect`: dials the server, blocks briefly waiting for
/// the assigned-seat handshake, then sets `host.transport.local_seat()` so
/// outgoing inputs are stamped correctly.
///
/// Network failures abort multiplayer startup so the caller can return
/// to the main menu instead of silently launching a different local game.
pub(super) async fn setup_multiplayer_session(
    host: &mut Host,
    args: &crate::main_entry::MissionRequest,
    authoritative_mission_id: &str,
    authoritative_rng_seed: u64,
    authoritative_sim_config: robin_engine::engine::SimConfig,
    campaign: &crate::multiplayer::MultiplayerCampaignSession,
) -> Result<(), MultiplayerSessionError> {
    // Welcome and the host's installed session must carry the lobby roster.
    // Level preparation uses these session values as its final authority.
    let authoritative_sim_config = super::setup::launch_sim_config(authoritative_sim_config, args)
        .map_err(|error| {
            MultiplayerSessionError::Setup(SessionSetupFailure::InvalidLaunch(
                error.to_string().into(),
            ))
        })?;
    session_setup::establish(
        host,
        args,
        authoritative_mission_id,
        authoritative_rng_seed,
        authoritative_sim_config,
        campaign,
    )
    .await
    .map_err(MultiplayerSessionError::Setup)?;
    if let Some(net) = host.transport.net() {
        if host.transport.local_seat() == robin_engine::player_command::PlayerId::HOST {
            host.effects
                .bind_modal_session(net.modal_effect_admission());
        } else {
            host.effects.bind_remote_modal_session();
        }
    }
    Ok(())
}

// Transport bring-up behind `setup_multiplayer_session`; without the feature
// the stand-in only rejects multiplayer requests.
#[cfg(feature = "multiplayer")]
#[path = "multiplayer/session_setup.rs"]
pub(crate) mod session_setup;
#[cfg(not(feature = "multiplayer"))]
#[path = "multiplayer/session_setup_disabled.rs"]
mod session_setup;

#[cfg(any(test, all(feature = "multiplayer", not(target_arch = "wasm32"))))]
fn resolve_publication_preference(cli_override: Option<bool>, saved: bool) -> bool {
    cli_override.unwrap_or(saved)
}

#[cfg(any(test, feature = "multiplayer"))]
fn validate_multiplayer_launch_args(
    args: &crate::main_entry::MissionRequest,
) -> Result<(), SessionSetupFailure> {
    if args.multiplayer.server && args.multiplayer.connect.is_some() {
        return Err(SessionSetupFailure::InvalidLaunch(
            "multiplayer host and client modes are mutually exclusive".into(),
        ));
    }
    if args.multiplayer.coop.campaign {
        let joined = args.multiplayer.server || args.multiplayer.connect.is_some();
        if !joined {
            return Err(SessionSetupFailure::InvalidLaunch(
                "a campaign session needs --server or --connect; it is one host's campaign".into(),
            ));
        }
        if args.multiplayer.expected_players.is_none() {
            return Err(SessionSetupFailure::InvalidLaunch(
                "a campaign session needs its fixed party size (--mp-expected-players), because the campaign's roster is the host's"
                    .into(),
            ));
        }
    }
    if let Some(expected) = args.multiplayer.expected_players
        && !(1..=crate::multiplayer::MAX_MULTIPLAYER_PLAYERS).contains(&expected)
    {
        return Err(SessionSetupFailure::InvalidLaunch(
            format!(
                "multiplayer expected player count must be between 1 and {}",
                crate::multiplayer::MAX_MULTIPLAYER_PLAYERS
            )
            .into(),
        ));
    }
    let multiplayer = args.multiplayer.server || args.multiplayer.connect.is_some();
    let replay = args.replay.is_some() || args.replay_data.is_some();
    if multiplayer && replay {
        return Err(SessionSetupFailure::InvalidLaunch(
            "multiplayer cannot be combined with replay playback; Welcome mission/seed/SimConfig must be the sole frame-0 authority"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "multiplayer", test))]
fn validate_preflighted_content(
    expected_bytes: Option<&[u8]>,
    offered: Option<&robin_engine::multiplayer::DistributedModOffer>,
) -> Result<(), SessionSetupFailure> {
    let content = |message: String| SessionSetupFailure::Content(message.into());
    match (expected_bytes, offered) {
        (Some(expected_bytes), Some(offered)) => {
            let expected = crate::distributed_mod::DistributedModPackage::decode(expected_bytes)
                .map_err(|error| {
                    content(format!("prepared full-mod package is invalid: {error}"))
                })?;
            let expected_offer = crate::distributed_mod::make_distributed_mod_offer(
                &expected,
                expected_bytes.len() as u64,
                offered.host_endpoint_id.clone(),
            )
            .map_err(|error| content(format!("derive prepared content offer: {error}")))?;
            if offered != &expected_offer {
                return Err(content(format!(
                    "host content changed after preflight from {} to {}",
                    robin_engine::spellforge::hex_hash(&expected_offer.full_mod_sha256),
                    robin_engine::spellforge::hex_hash(&offered.full_mod_sha256)
                )));
            }
            Ok(())
        }
        (Some(expected_bytes), None) => {
            let expected = crate::distributed_mod::DistributedModPackage::decode(expected_bytes)
                .map_err(|error| {
                    content(format!("prepared full-mod package is invalid: {error}"))
                })?;
            Err(content(format!(
                "host omitted preflighted content {} on reconnect",
                robin_engine::spellforge::hex_hash(&expected.package.manifest.full_mod_sha256)
            )))
        }
        (None, Some(offered)) => Err(content(format!(
            "host introduced un-preflighted content {}",
            robin_engine::spellforge::hex_hash(&offered.full_mod_sha256)
        ))),
        (None, None) => Ok(()),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod story_regression;

#[cfg(test)]
mod tests {
    use super::{
        MultiplayerAdmissionEvent, MultiplayerSessionError, SessionProtocolFailure,
        attach_snapshot_spellforge_runtime, drain_net_inputs, resolve_publication_preference,
        rewind_from_recent_timeline_history, validate_multiplayer_launch_args,
        validate_preflighted_content,
    };
    use crate::host::Host;
    use crate::multiplayer::{NetChannels, NetEvent, NetEventSender, NetOutbound};
    use crate::rewind::RewindBuffer;
    use robin_engine::campaign::Campaign;
    use robin_engine::engine::{Engine, LevelAssets};
    use robin_engine::engine_manager::EngineManager;
    use robin_engine::player_command::{PlayerCommand, PlayerId, PlayerInput};
    use robin_engine::sim_timeline::RestorePolicy;

    use robin_engine::spellforge::{
        SPELLFORGE_CONTRACT_VERSION, SpellforgePackage, SpellforgeRuntime, SpellforgeScriptMode,
    };

    fn spellforge_package(source: &str) -> SpellforgePackage {
        let mut package = SpellforgePackage {
            contract_version: SPELLFORGE_CONTRACT_VERSION,
            vm_abi: robin_spellforge::spellforge_vm_abi().to_owned(),
            script_mode: SpellforgeScriptMode::Replace,
            entrypoint: "mission.lua".to_owned(),
            files: std::collections::BTreeMap::from([(
                "mission.lua".to_owned(),
                source.as_bytes().to_vec(),
            )]),
            sha256: [0; 32],
        };
        package.sha256 = robin_spellforge::compute_package_sha256(&package);
        package
    }

    fn distributed_package_and_offer() -> (Vec<u8>, robin_engine::multiplayer::DistributedModOffer)
    {
        use std::io::{Cursor, Write};

        let mut rhm = Vec::new();
        rhm.extend_from_slice(b"DUTY");
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&2u32.to_le_bytes());
        rhm.extend_from_slice(b"FOOT");
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&4u32.to_le_bytes());
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&5u32.to_le_bytes());
        rhm.extend_from_slice(&7u16.to_le_bytes());
        rhm.extend_from_slice(b"TestMap");
        rhm.extend_from_slice(&0u32.to_le_bytes());
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "Data/Levels/TestMission.rhm",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(&rhm).unwrap();
        zip.start_file(
            "Data/Levels/TestMap.rhp",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"map-art-audio-text-fixture").unwrap();
        let archive = zip.finish().unwrap().into_inner();
        let package = crate::distributed_mod::DistributedModPackage::build(
            "test-mod".into(),
            "Test Mod".into(),
            "Test Author".into(),
            "1".into(),
            "https://example.invalid/test".into(),
            "CC0-1.0".into(),
            "TestMission".into(),
            "Data/Levels/TestMission.rhm".into(),
            "TestMap".into(),
            false,
            archive,
            None,
        )
        .unwrap();
        let encoded = package.package.encode().unwrap();
        let offer = crate::distributed_mod::make_distributed_mod_offer(
            &package,
            encoded.len() as u64,
            "authenticated-host-key".into(),
        )
        .unwrap();
        (encoded, offer)
    }

    fn network_drain_fixture() -> (
        Host,
        EngineManager,
        std::sync::Arc<LevelAssets>,
        NetEventSender,
        std::sync::mpsc::Receiver<NetOutbound>,
    ) {
        let (engine, assets) = robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
        let manager = EngineManager::new(engine);
        let (channels, incoming, outgoing, _, _) = NetChannels::new();
        let mut host = Host::default();
        host.transport = crate::host::HostTransport::test_session(channels, PlayerId(1));
        (
            host,
            manager,
            std::sync::Arc::new(assets),
            incoming,
            outgoing,
        )
    }

    #[test]
    fn host_waiting_for_begin_holds_commands_until_the_start_gate_opens() {
        use crate::game_session::runtime::MultiplayerAdmission;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        // The host waits for BeginSim after loading the mission; the deploy
        // commands are authored in exactly this phase.
        let admission = MultiplayerAdmission::HostWaitingForBegin;
        assert!(admission.holds_start_commands());
        channels.set_defer_inputs(admission.holds_start_commands());
        channels.set_gameplay_input_enabled(false);
        channels
            .send_input(PlayerCommand::DispatchStartupMessage {
                msg: 1000,
                arg1: 0,
                arg2: 0,
            })
            .unwrap();
        assert!(
            outgoing.try_recv().is_err(),
            "a deploy command posted before BeginSim is held, not dropped"
        );
        // BeginSim arrived and the wall-clock start gate opened.
        channels.set_defer_inputs(false);
        channels.set_gameplay_input_enabled(true);
        match outgoing
            .try_recv()
            .expect("the held deploy command is sent once the gate opens")
        {
            NetOutbound::Input { command, .. } => assert!(matches!(
                command,
                PlayerCommand::DispatchStartupMessage { msg: 1000, .. }
            )),
            _ => panic!("wrong outbound"),
        }
    }

    #[test]
    fn peer_local_story_effects_wait_for_host_but_other_effects_survive() {
        use robin_engine::engine::HostEffects;
        use robin_engine::player_command::ModalKind;
        let (mut host, _, _, _, _) = network_drain_fixture();
        let mut effects = HostEffects::default();
        effects.extend_popup_texts([42]);
        effects.extend_dialogues([9]);
        effects.set_draw_hidden = Some(true);
        host.apply_side_effects(effects);
        assert!(host.frontend.input.feedback.draw_hidden);
        assert!(
            host.effects.modals.is_empty(),
            "predicted story UI must await host announcement"
        );
        // Single-player still consumes simulation-originated story requests.
        let mut solo = Host::default();
        let mut effects = HostEffects::default();
        effects.extend_popup_texts([42]);
        solo.apply_side_effects(effects);
        assert_eq!(solo.effects.modals, [ModalKind::PopupText { text_id: 42 }]);
    }

    /// The unprepared launch a raw CLI configuration describes.
    fn launch_from_cli(cli: crate::main_entry::CliArgs) -> crate::main_entry::MissionRequest {
        crate::main_entry::MissionRequest::from(crate::main_entry::LaunchConfig {
            cli,
            ..Default::default()
        })
    }

    #[test]
    fn multiplayer_rejects_replay_before_engine_construction() {
        let args = launch_from_cli(crate::main_entry::CliArgs {
            connect: Some("127.0.0.1:7878".to_string()),
            replay: Some("session.rhrec.jsonl".to_string()),
            ..Default::default()
        });
        assert!(validate_multiplayer_launch_args(&args).is_err());

        let multiplayer_only = launch_from_cli(crate::main_entry::CliArgs {
            connect: Some("127.0.0.1:7878".to_string()),
            ..Default::default()
        });
        assert!(validate_multiplayer_launch_args(&multiplayer_only).is_ok());

        let peer_recording = launch_from_cli(crate::main_entry::CliArgs {
            connect: Some("127.0.0.1:7878".to_string()),
            record: Some("peer-canonical-replay.rhrec.jsonl".to_string()),
            ..Default::default()
        });
        assert!(validate_multiplayer_launch_args(&peer_recording).is_ok());
    }

    #[test]
    fn browser_publication_cli_override_precedes_saved_preference() {
        assert!(resolve_publication_preference(None, true));
        assert!(!resolve_publication_preference(None, false));
        assert!(resolve_publication_preference(Some(true), false));
        assert!(!resolve_publication_preference(Some(false), true));
    }

    #[test]
    fn multiplayer_launch_rejects_ambiguous_mode_and_player_count() {
        let both = launch_from_cli(crate::main_entry::CliArgs {
            server: true,
            connect: Some("host".to_string()),
            ..Default::default()
        });
        assert!(validate_multiplayer_launch_args(&both).is_err());

        let too_many = launch_from_cli(crate::main_entry::CliArgs {
            server: true,
            mp_expected_players: Some(6),
            ..Default::default()
        });
        assert!(validate_multiplayer_launch_args(&too_many).is_err());
    }

    #[test]
    fn campaign_launch_needs_a_joined_session_and_a_party_size() {
        for (campaign, server, connect, players, valid) in [
            (true, false, None, Some(2), false),
            (true, false, None, None, false),
            (true, true, None, None, false),
            (true, true, None, Some(2), true),
            (true, false, Some("host-key"), Some(2), true),
            (false, false, None, None, true),
        ] {
            let args = launch_from_cli(crate::main_entry::CliArgs {
                mp_campaign: campaign,
                server,
                connect: connect.map(str::to_owned),
                mp_expected_players: players,
                ..Default::default()
            });
            assert_eq!(
                validate_multiplayer_launch_args(&args).is_ok(),
                valid,
                "campaign={campaign} server={server} connect={connect:?} players={players:?}"
            );
        }
    }

    #[test]
    fn lobby_preflight_requires_the_exact_reconnect_offer_without_downgrade() {
        let (encoded, offer) = distributed_package_and_offer();
        assert!(validate_preflighted_content(Some(&encoded), Some(&offer)).is_ok());
        assert!(validate_preflighted_content(None, None).is_ok());
        assert!(validate_preflighted_content(Some(&encoded), None).is_err());
        assert!(validate_preflighted_content(None, Some(&offer)).is_err());

        let mut metadata_changed = offer.clone();
        metadata_changed.title.push_str(" impersonated");
        assert!(
            validate_preflighted_content(Some(&encoded), Some(&metadata_changed)).is_err(),
            "matching package hashes do not excuse changed consent metadata"
        );
    }

    #[test]
    fn host_snapshot_supplies_exact_spellforge_runtime_to_peer() {
        let package = spellforge_package("function Initialize() return 0 end");
        let runtime: std::sync::Arc<dyn SpellforgeRuntime> = std::sync::Arc::new(
            robin_spellforge::SpellforgeRuntime51::new(package.clone()).unwrap(),
        );
        let mut host_assets = LevelAssets::new();
        host_assets.attachments.spellforge_runtime = Some(runtime);
        let snapshot = Engine::new_for_test(1024.0, 768.0, Campaign::default(), &mut host_assets)
            .expect("Spellforge host snapshot");

        let mut peer_assets = std::sync::Arc::new(LevelAssets::new());
        attach_snapshot_spellforge_runtime(&snapshot, &mut peer_assets, || Ok(true)).unwrap();

        let attached = peer_assets
            .attachments
            .spellforge_runtime
            .as_ref()
            .expect("peer runtime attached");
        assert_eq!(attached.package(), &package);
        let adopted = Engine::adopt_authoritative_snapshot(snapshot, peer_assets.as_ref())
            .expect("snapshot package matches the peer runtime reconstructed from it");
        assert_eq!(adopted.spellforge_package().as_deref(), Some(&package));
    }

    #[test]
    fn peer_gameplay_opt_out_rejects_spellforge_snapshot() {
        let package = spellforge_package("function Initialize() return 0 end");
        let runtime: std::sync::Arc<dyn SpellforgeRuntime> = std::sync::Arc::new(
            robin_spellforge::SpellforgeRuntime51::new(package.clone()).unwrap(),
        );
        let mut host_assets = LevelAssets::new();
        host_assets.attachments.spellforge_runtime = Some(runtime);
        let snapshot = Engine::new_for_test(1024.0, 768.0, Campaign::default(), &mut host_assets)
            .expect("Spellforge host snapshot");

        let mut peer_assets = std::sync::Arc::new(LevelAssets::new());
        let error = attach_snapshot_spellforge_runtime(&snapshot, &mut peer_assets, || Ok(false))
            .expect_err("disabled Spellforge must reject host package");
        assert!(error.contains("disabled in Gameplay settings"));
        assert!(peer_assets.attachments.spellforge_runtime.is_none());
    }

    fn transition_engine_with_property_maps(engine: &Engine) -> Engine {
        use robin_engine::element::SendMessageCommand;
        use robin_engine::sequence::{Sequence, SequenceElement, SequenceManager};
        let mut sequences = SequenceManager::new();
        for index in 0..16 {
            let mut sequence = Sequence::new();
            sequence.append_element(SequenceElement::new_send_message(
                1,
                None,
                SendMessageCommand::new(7, index, index + 1),
            ));
            sequences.insert_sequence(sequence);
        }
        let mut state = serde_json::to_value(engine).unwrap();
        state["orders"]["sequence_manager"] = serde_json::to_value(sequences).unwrap();
        serde_json::from_value(state).unwrap()
    }

    #[test]
    fn snapshot_transition_accepts_property_maps_without_requiring_wire_order() {
        use crate::host::{PendingSnapshotTransitionPayload, SnapshotSave};
        use robin_engine::game_operation::GameCode;
        use robin_engine::multiplayer::{
            MultiplayerSessionId, SnapshotTransitionId, SnapshotTransitionPayload,
        };
        for campaign_exit in [false, true] {
            let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
            let session_id = MultiplayerSessionId([41; 32]);
            host.transport
                .net()
                .unwrap()
                .install_session_id(session_id)
                .unwrap();
            let id = SnapshotTransitionId {
                session_id,
                sequence: 1,
            };
            let engine = transition_engine_with_property_maps(&manager.engine);
            let hash = robin_engine::replay::state_hash(&engine);
            let payload = if campaign_exit {
                SnapshotTransitionPayload::CampaignExit {
                    exit_code: GameCode::LevelSucceeded,
                    engine_bytes: engine.encode_native_snapshot(),
                    state_hash: hash,
                }
            } else {
                let save =
                    crate::save_file::GameSaveFile::capture(&engine, &host, 1, "Checkpoint".into());
                SnapshotTransitionPayload::Save {
                    mission_id: 1,
                    save_bytes: serde_json::to_vec(&save).unwrap(),
                    state_hash: hash,
                }
            };
            incoming
                .send(NetEvent::PrepareSnapshotTransition { id, payload })
                .unwrap();
            let mut network =
                super::super::runtime::reconciliation::NetworkReconciliation::default();
            let mut rewind = RewindBuffer::new();
            let _result = drain_net_inputs(
                &mut host,
                &mut manager,
                0,
                &mut network,
                &mut assets,
                &mut rewind,
            )
            .expect("valid state does not require canonical map serialization");
            assert!(host.transport.reconnecting());
            assert!(
                matches!(outgoing.try_recv().unwrap(), NetOutbound::SnapshotTransitionReady { id: ack } if ack == id)
            );
            assert!(
                host.transport
                    .take_committed_snapshot_transition()
                    .is_none()
            );
            incoming
                .send(NetEvent::CommitSnapshotTransition { id })
                .unwrap();
            drain_net_inputs(
                &mut host,
                &mut manager,
                0,
                &mut network,
                &mut assets,
                &mut rewind,
            )
            .unwrap();
            let committed = host.transport.take_committed_snapshot_transition().unwrap();
            let restored = match committed.into_payload() {
                PendingSnapshotTransitionPayload::CampaignExit {
                    engine: Some(engine),
                    ..
                } => *engine,
                PendingSnapshotTransitionPayload::Save {
                    load: SnapshotSave::Remote { save, .. },
                } => save.engine,
                _ => panic!("expected the validated remote payload"),
            };
            assert_eq!(robin_engine::replay::state_hash(&restored), hash);
            assert!(
                host.transport
                    .take_committed_snapshot_transition()
                    .is_none()
            );
        }
    }

    #[test]
    fn snapshot_transition_keeps_its_hold_when_cached_begin_arrives() {
        use crate::host::{PendingSnapshotTransition, PendingSnapshotTransitionPayload};
        use robin_engine::game_operation::GameCode;
        use robin_engine::multiplayer::{MultiplayerSessionId, SnapshotTransitionId};
        let (mut host, mut manager, mut assets, incoming, _) = network_drain_fixture();
        let id = SnapshotTransitionId {
            session_id: MultiplayerSessionId([42; 32]),
            sequence: 1,
        };
        host.transport
            .prepare_snapshot_transition(PendingSnapshotTransition::new(
                id,
                PendingSnapshotTransitionPayload::CampaignExit {
                    exit_code: GameCode::LevelSucceeded,
                    engine: None,
                },
                0,
            ));
        incoming
            .send(NetEvent::BeginSim {
                frame: 17,
                start_epoch_ms: 0,
            })
            .unwrap();
        incoming
            .send(NetEvent::CommitSnapshotTransition { id })
            .unwrap();
        let result = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut RewindBuffer::new(),
        )
        .unwrap();
        assert!(host.transport.reconnecting());
        assert!(result.admission_events.is_empty());
        assert_eq!(result.adopted_frame, None);
        assert_eq!(
            host.transport
                .take_committed_snapshot_transition()
                .unwrap()
                .id(),
            id
        );
    }

    #[test]
    fn snapshot_is_adopted_before_ready_is_announced() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let mut snapshot = manager.engine.clone();
        snapshot
            .advance_frame(
                &assets,
                robin_engine::engine::SimulationFrameInput::new(vec![
                    PlayerCommand::SetAmountOfSpeaking { amount: 9 }.into(),
                    PlayerCommand::SetUnbindingEnabled { enabled: false }.into(),
                ])
                .with_hourglass(false),
            )
            .expect("snapshot command admission");
        let engine_bytes = snapshot.encode_native_snapshot();
        let declared = robin_engine::replay::state_hash(&snapshot);
        incoming
            .send(NetEvent::InitialSnapshot {
                frame: 0,
                engine_bytes,
                state_hash: declared,
            })
            .expect("queue snapshot");
        let mut rewind = RewindBuffer::new();
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");

        assert!(drain.rewrote_sim_state);
        assert_eq!(manager.engine.sim_config().amount_of_speaking, 9);
        assert!(!manager.engine.sim_config().enable_unbinding);
        assert_eq!(
            robin_engine::replay::state_hash(&manager.engine),
            declared,
            "the adopted engine is exactly the state the host declared"
        );
        assert_eq!(
            drain.admission_events,
            [MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame: 0 }]
        );
        assert!(matches!(
            outgoing.recv().expect("ReadyToSim after adoption"),
            NetOutbound::ReadyToSim { frame: 0 }
        ));
    }

    #[test]
    fn initial_snapshot_rejects_a_hash_that_the_bytes_do_not_reproduce() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let before = robin_engine::replay::state_hash(&manager.engine);
        let engine_bytes = manager.engine.encode_native_snapshot();
        incoming
            .send(NetEvent::InitialSnapshot {
                frame: 32,
                engine_bytes,
                state_hash: before ^ 1,
            })
            .expect("queue mislabelled snapshot");
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut RewindBuffer::new(),
        )
        .err()
        .expect("a snapshot that does not match its declared hash is fatal");
        assert!(matches!(
            error,
            MultiplayerSessionError::Protocol(SessionProtocolFailure::SnapshotHashMismatch {
                transfer: "initial snapshot",
                frame: 32,
                ..
            })
        ));
        assert_eq!(
            robin_engine::replay::state_hash(&manager.engine),
            before,
            "the rejected snapshot never replaces the live engine"
        );
        assert!(outgoing.try_recv().is_err());
    }

    #[test]
    fn lossy_save_transition_payload_is_rejected_by_the_state_hash() {
        use robin_engine::multiplayer::{
            MultiplayerSessionId, SnapshotTransitionId, SnapshotTransitionPayload,
        };
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let session_id = MultiplayerSessionId([41; 32]);
        host.transport
            .net()
            .unwrap()
            .install_session_id(session_id)
            .unwrap();
        let id = SnapshotTransitionId {
            session_id,
            sequence: 1,
        };
        let save =
            crate::save_file::GameSaveFile::capture(&manager.engine, &host, 1, "Checkpoint".into());
        let declared = robin_engine::replay::state_hash(&save.engine);
        let mut lossy = save;
        lossy.engine.test_set_frame_counter(999);
        let save_bytes = serde_json::to_vec(&lossy).unwrap();
        incoming
            .send(NetEvent::PrepareSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id: 1,
                    save_bytes,
                    state_hash: declared,
                },
            })
            .unwrap();
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut RewindBuffer::new(),
        )
        .err()
        .expect("a payload that does not reproduce its declared hash is fatal");
        assert!(matches!(
            error,
            MultiplayerSessionError::Protocol(SessionProtocolFailure::TransitionHashMismatch {
                transfer: "save transition",
                ..
            })
        ));
        assert!(outgoing.try_recv().is_err());
        assert!(host.transport.pending_snapshot_transition().is_none());
        assert!(!host.transport.reconnecting());
    }

    #[test]
    fn campaign_exit_transition_rejects_a_hash_that_the_bytes_do_not_reproduce() {
        use robin_engine::game_operation::GameCode;
        use robin_engine::multiplayer::{
            MultiplayerSessionId, SnapshotTransitionId, SnapshotTransitionPayload,
        };
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let session_id = MultiplayerSessionId([42; 32]);
        host.transport
            .net()
            .unwrap()
            .install_session_id(session_id)
            .unwrap();
        let id = SnapshotTransitionId {
            session_id,
            sequence: 1,
        };
        let engine_bytes = manager.engine.encode_native_snapshot();
        let declared = robin_engine::replay::state_hash(&manager.engine) ^ 1;
        incoming
            .send(NetEvent::PrepareSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::CampaignExit {
                    exit_code: GameCode::LevelSucceeded,
                    engine_bytes,
                    state_hash: declared,
                },
            })
            .unwrap();
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut RewindBuffer::new(),
        )
        .err()
        .expect("a payload that does not reproduce its declared hash is fatal");
        assert!(matches!(
            error,
            MultiplayerSessionError::Protocol(SessionProtocolFailure::TransitionHashMismatch {
                transfer: "campaign exit transition",
                ..
            })
        ));
        assert!(outgoing.try_recv().is_err());
        assert!(host.transport.pending_snapshot_transition().is_none());
    }

    #[test]
    fn save_json_round_trip_preserves_the_state_hash() {
        let (host, manager, ..) = network_drain_fixture();
        let save =
            crate::save_file::GameSaveFile::capture(&manager.engine, &host, 1, "Checkpoint".into());
        let decoded: crate::save_file::GameSaveFile =
            serde_json::from_slice(&serde_json::to_vec(&save).unwrap()).unwrap();
        assert_eq!(
            robin_engine::replay::state_hash(&decoded.engine),
            robin_engine::replay::state_hash(&save.engine)
        );
    }

    #[test]
    fn mid_mission_snapshot_seeds_history_between_sparse_boundaries() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let engine_bytes = manager.engine.encode_native_snapshot();
        incoming
            .send(NetEvent::InitialSnapshot {
                frame: 32,
                engine_bytes,
                state_hash: robin_engine::replay::state_hash(&manager.engine),
            })
            .expect("queue mid-mission snapshot");
        let mut rewind = RewindBuffer::new();
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            31,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");
        assert_eq!(drain.adopted_frame, Some(32));
        assert!(matches!(
            outgoing.recv().expect("ReadyToSim after adoption"),
            NetOutbound::ReadyToSim { frame: 32 }
        ));

        rewind.begin_frame(32, &manager.engine);
        rewind.end_frame_input(robin_engine::engine::SimulationFrameInput::default());
        assert!(rewind.frame_for(32).is_some());
        assert_eq!(rewind.oldest_cmd_frame(), 32);
    }

    #[test]
    fn reconnect_adopts_older_host_snapshot_and_discards_prediction_future() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        host.transport.await_authoritative_snapshot();
        let engine_bytes = manager.engine.encode_native_snapshot();
        incoming
            .send(NetEvent::InitialSnapshot {
                frame: 30,
                engine_bytes,
                state_hash: robin_engine::replay::state_hash(&manager.engine),
            })
            .expect("queue reconnect snapshot");
        let mut rewind = RewindBuffer::new();
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();
        pending.admit_remote_hash(36, 0x0BAD_5EED);
        pending
            .queue_input(
                super::TimelineFrame::from_wire(36),
                PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
            )
            .unwrap();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            35,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");

        assert_eq!(drain.adopted_frame, Some(30));
        assert!(drain.rewrote_sim_state);
        assert!(
            host.transport.reconnecting(),
            "controls stay disabled until the ready barrier releases"
        );
        assert!(
            pending.pending_frame_count() == 0,
            "old predicted inputs must not cross sessions"
        );
        assert!(
            pending
                .take_due_comparisons(robin_engine::replay::TimelineFrame::from_wire(100))
                .is_empty(),
            "old peer hashes must not cross sessions"
        );
        assert_eq!(rewind.oldest_reachable_frame(), Some(30));
        assert!(
            rewind
                .restore_recent(&assets, 30, RestorePolicy::Exact)
                .is_some()
        );
        assert!(matches!(
            outgoing
                .recv()
                .expect("ReadyToSim after reconnect adoption"),
            NetOutbound::ReadyToSim { frame: 30 }
        ));
        incoming
            .send(NetEvent::BeginSim {
                frame: 30,
                start_epoch_ms: 123,
            })
            .unwrap();
        let _ = drain_net_inputs(
            &mut host,
            &mut manager,
            30,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");
        assert!(!host.transport.reconnecting());
    }

    #[test]
    fn disconnect_seat_purges_that_seats_pending_inputs() {
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        let mut rewind = RewindBuffer::new();
        let mut network = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let current = 10;
        for (seat, frame) in [(2, current + 2), (2, current + 3), (3, current + 2)] {
            network
                .queue_input(
                    super::TimelineFrame::from_wire(frame),
                    PlayerInput::new(PlayerId(seat), PlayerCommand::CrouchDown),
                )
                .unwrap();
        }
        incoming
            .send(NetEvent::Input {
                server_frame: current,
                origin_frame: current,
                target_frame: current,
                input: PlayerInput::host(PlayerCommand::DisconnectSeat {
                    player_id: PlayerId(2),
                }),
            })
            .unwrap();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            current,
            &mut network,
            &mut assets,
            &mut rewind,
        )
        .expect("disconnect drain succeeds");

        assert!(
            drain.inputs.iter().any(|input| matches!(
                &input.command,
                PlayerCommand::DisconnectSeat { player_id } if *player_id == PlayerId(2)
            )),
            "the disconnect command applies on its target frame"
        );
        assert_eq!(
            network.pending_frame_count(),
            1,
            "only seat 3's frame survives the purge"
        );
        let surviving = network.take_inputs(super::TimelineFrame::from_wire(current + 2));
        assert_eq!(
            surviving
                .iter()
                .map(|input| input.player_id)
                .collect::<Vec<_>>(),
            vec![PlayerId(3)]
        );
        assert!(
            network
                .take_inputs(super::TimelineFrame::from_wire(current + 3))
                .is_empty(),
            "the disconnected seat's later frame is gone"
        );
    }

    #[test]
    fn late_disconnect_keeps_that_seats_in_flight_late_input() {
        use robin_engine::engine::SimulationFrameInput;

        // A seat's late input arrives in the same batch as its (also late)
        // DisconnectSeat. The input is a past-frame command the seat authored
        // while present, so the rollback must still splice it: dropping it
        // would diverge this client from one that received it a batch earlier.
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        let late = PlayerInput::new(PlayerId(2), PlayerCommand::SetLockAlt(true));
        let disconnect = PlayerInput::host(PlayerCommand::DisconnectSeat {
            player_id: PlayerId(2),
        });

        // `expected` is a seat that applied both commands on their frames.
        let mut expected = manager.engine.clone();
        let mut rewind = RewindBuffer::new();
        for frame in 0..3 {
            rewind.begin_frame(frame, &manager.engine);
            let input = SimulationFrameInput::default();
            manager
                .engine
                .advance_frame(&assets, input.clone())
                .unwrap();
            rewind.end_frame_input(input);
            let authoritative = match frame {
                1 => SimulationFrameInput::new(vec![late.clone().into()]),
                2 => SimulationFrameInput::new(vec![disconnect.clone().into()]),
                _ => SimulationFrameInput::default(),
            };
            expected.advance_frame(&assets, authoritative).unwrap();
        }

        for (target_frame, input) in [(1, late), (2, disconnect)] {
            incoming
                .send(NetEvent::Input {
                    server_frame: 2,
                    origin_frame: target_frame,
                    target_frame,
                    input,
                })
                .unwrap();
        }

        let _drain = drain_net_inputs(
            &mut host,
            &mut manager,
            3,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut rewind,
        )
        .expect("late disconnect drain succeeds");

        assert_eq!(
            robin_engine::replay::state_hash(&manager.engine),
            robin_engine::replay::state_hash(&expected),
            "the in-flight late input of the disconnecting seat must still be spliced"
        );
    }

    #[test]
    fn future_target_flood_stops_at_the_per_seat_cap() {
        use super::super::runtime::reconciliation::MAX_PENDING_INPUT_FRAMES_PER_SEAT;

        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        let mut rewind = RewindBuffer::new();
        let mut network = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let current = 10;
        let limit = MAX_PENDING_INPUT_FRAMES_PER_SEAT;
        let over_limit = limit as u32 + 1;
        for offset in 1..=over_limit {
            incoming
                .send(NetEvent::Input {
                    server_frame: current,
                    origin_frame: current,
                    target_frame: current + offset,
                    input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
                })
                .unwrap();
        }

        drain_net_inputs(
            &mut host,
            &mut manager,
            current,
            &mut network,
            &mut assets,
            &mut rewind,
        )
        .expect("flood drain succeeds");

        assert_eq!(network.pending_frame_count(), limit);
        assert!(
            network
                .take_inputs(super::TimelineFrame::from_wire(current + over_limit))
                .is_empty(),
            "the over-limit target was rejected"
        );
        assert_eq!(
            network
                .take_inputs(super::TimelineFrame::from_wire(current + 1))
                .len(),
            1,
            "an admitted earlier target still holds its command"
        );
    }

    #[test]
    fn closed_worker_fails_the_mission_drain_instead_of_waiting_for_reconnect() {
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        drop(incoming);
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
            &mut assets,
            &mut RewindBuffer::new(),
        )
        .err()
        .expect("remote fault must fail the drain");
        assert!(
            error
                .to_string()
                .contains("transport worker closed its event channel")
        );
        assert!(matches!(error, MultiplayerSessionError::Protocol(_)));
    }

    #[test]
    fn fatal_transport_event_fails_the_mission_drain_loudly() {
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        incoming
            .send(NetEvent::Fatal(robin_engine::multiplayer::NetFatal::new(
                crate::multiplayer::MultiplayerError::LocalState("test transport failure".into()),
            )))
            .expect("queue fatal event");
        let mut rewind = RewindBuffer::new();
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .err()
        .expect("remote fault must fail the drain");
        assert!(error.to_string().contains("test transport failure"));
        assert!(matches!(error, MultiplayerSessionError::Protocol(_)));
    }

    /// RH-013: the host is the authority for its own cursor. A `BeginSim` that
    /// announces another frame is refused before it can move the host.
    #[test]
    fn host_rejects_a_begin_frame_it_did_not_announce() {
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        host.transport.test_local_seat(PlayerId::HOST);
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let mut rewind = RewindBuffer::new();
        incoming
            .send(NetEvent::BeginSim {
                frame: 99,
                start_epoch_ms: 0,
            })
            .unwrap();
        let error = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .err()
        .expect("a host BeginSim must not move the host off its own frame");
        assert!(
            error
                .to_string()
                .contains("host BeginSim announced frame 99"),
            "{error}"
        );

        incoming
            .send(NetEvent::BeginSim {
                frame: 0,
                start_epoch_ms: 0,
            })
            .unwrap();
        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("the host's own frame releases the barrier");
        assert_eq!(
            drain.admission_events,
            [MultiplayerAdmissionEvent::BeginSim {
                frame: 0,
                start_epoch_ms: 0,
            }]
        );
    }

    #[test]
    fn malformed_remote_snapshots_fail_without_changing_the_engine() {
        for frame in [0, 1] {
            let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
            let before = manager.engine.encode_native_snapshot();
            incoming
                .send(NetEvent::InitialSnapshot {
                    frame,
                    engine_bytes: vec![0, 1, 2],
                    state_hash: 0,
                })
                .unwrap();
            let result = drain_net_inputs(
                &mut host,
                &mut manager,
                0,
                &mut super::super::runtime::reconciliation::NetworkReconciliation::default(),
                &mut assets,
                &mut RewindBuffer::new(),
            );
            assert!(matches!(result, Err(MultiplayerSessionError::Protocol(_))));
            assert_eq!(before, manager.engine.encode_native_snapshot());
        }
    }

    /// The transport retries a lost peer link on its own; that is not an
    /// eviction, and a poller reading `seat_evicted` would conclude a
    /// participant was removed. A reconnect is its own pair of facts.
    #[test]
    fn a_transport_reconnect_is_not_an_eviction() {
        let _events = crate::observability::isolate_session_events();
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        let mut rewind = RewindBuffer::new();
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();
        let since =
            crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        incoming.send(NetEvent::Disconnected).unwrap();
        drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("disconnect drains");
        incoming.send(NetEvent::Reconnected).unwrap();
        drain_net_inputs(
            &mut host,
            &mut manager,
            0,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("reconnect drains");

        let page = crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        let kinds: Vec<&str> = page
            .events
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .filter(|kind| kind.starts_with("transport_") || kind.starts_with("seat_"))
            .collect();
        assert_eq!(
            kinds,
            ["transport_disconnected", "transport_reconnected"],
            "{page:?}"
        );
        assert!(
            !kinds.contains(&"seat_evicted"),
            "a reconnect evicts nobody: {page:?}"
        );
    }

    fn rewind_with_horizon(manager: &EngineManager, start: u32, end: u32) -> RewindBuffer {
        let mut rewind = RewindBuffer::new();
        // Model a snapshot-adopted history: an arbitrary start frame needs
        // an anchor before its inputs can form a replayable journal.
        rewind.seed_initial_anchor(start, &manager.engine);
        for frame in start..end {
            rewind.begin_frame(frame, &manager.engine);
            rewind.end_frame_input(robin_engine::engine::SimulationFrameInput::default());
        }
        assert_eq!(rewind.oldest_cmd_frame(), start);
        rewind
    }

    #[test]
    fn client_too_old_input_requests_a_complete_snapshot_reconnect() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        let mut rewind = rewind_with_horizon(&manager, 25, 35);
        incoming
            .send(NetEvent::Input {
                server_frame: 35,
                origin_frame: 23,
                target_frame: 24,
                input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
            })
            .expect("queue stale input");
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            35,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");

        assert!(host.transport.reconnecting());
        assert!(pending.pending_frame_count() == 0);
        assert_eq!(
            drain.admission_events,
            [MultiplayerAdmissionEvent::Disconnected]
        );
        assert!(drain.inputs.is_empty());
        assert!(matches!(
            outgoing.try_recv().expect("reconnect request"),
            NetOutbound::ReconnectForSnapshot {
                player_id: PlayerId(1),
                reason,
            } if reason.contains("rollback horizon")
        ));
    }

    #[test]
    fn host_too_old_peer_input_reconnects_every_predicting_client() {
        let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
        host.transport.test_local_seat(PlayerId::HOST);
        let mut rewind = rewind_with_horizon(&manager, 25, 35);
        incoming
            .send(NetEvent::Input {
                server_frame: 35,
                origin_frame: 23,
                target_frame: 24,
                input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
            })
            .expect("queue stale peer input");
        let mut pending = super::super::runtime::reconciliation::NetworkReconciliation::default();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            35,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");

        assert!(host.transport.reconnecting());
        assert_eq!(
            drain.admission_events,
            [MultiplayerAdmissionEvent::HostResynchronizing { frame: 35 }]
        );
        assert!(drain.inputs.is_empty());
        assert!(matches!(
            outgoing.try_recv().expect("reconnect-all request"),
            NetOutbound::ReconnectAllForSnapshot { reason }
                if reason.contains("rollback horizon")
        ));
        assert!(matches!(
            outgoing.try_recv().expect("replacement host readiness"),
            NetOutbound::ReadyToSim { frame: 35 }
        ));
        incoming
            .send(NetEvent::Input {
                server_frame: 35,
                origin_frame: 23,
                target_frame: 24,
                input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
            })
            .expect("second obsolete input queued before disconnect");
        let repeated = drain_net_inputs(
            &mut host,
            &mut manager,
            35,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");
        assert!(repeated.admission_events.is_empty());
        assert!(
            outgoing.try_recv().is_err(),
            "already pending replacement must not reset again"
        );
        let published_hash = robin_engine::replay::state_hash(&manager.engine);
        for target_frame in [30, 35, 40] {
            incoming
                .send(NetEvent::Input {
                    server_frame: 35,
                    origin_frame: target_frame,
                    target_frame,
                    input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
                })
                .expect("in-flight viable input during replacement");
        }
        let frozen = drain_net_inputs(
            &mut host,
            &mut manager,
            35,
            &mut pending,
            &mut assets,
            &mut rewind,
        )
        .expect("network drain succeeds");
        assert!(frozen.inputs.is_empty());
        assert!(frozen.rollback.is_none());
        assert!(pending.pending_frame_count() == 0);
        assert_eq!(
            robin_engine::replay::state_hash(&manager.engine),
            published_hash
        );
    }

    #[test]
    fn rollback_rebuilds_stale_speech_facts_and_retains_replayable_history() {
        use robin_engine::engine::{ExternalFacts, SimulationFrameInput, SoundBoundary};
        for dense_checkpoint in [false, true] {
            let (mut host, mut manager, mut assets, incoming, outgoing) = network_drain_fixture();
            let mut rewind = RewindBuffer::new();
            for frame in 0..2 {
                rewind.begin_frame(frame, &manager.engine);
                let input = if frame == 1 {
                    SimulationFrameInput::default().with_external_facts(
                        ExternalFacts::default().with_sound_boundary(SoundBoundary::live(vec![
                            robin_engine::sound::ResolvedExclamation {
                                actor_id: 74,
                                exclamation_id: 8,
                                identifier: 8,
                                duration_frames: 1,
                            },
                        ])),
                    )
                } else {
                    SimulationFrameInput::default()
                };
                if frame == 1 {
                    rewind.end_paused_input(frame, input.clone().with_hourglass(false));
                }
                rewind.end_frame_input(input);
            }
            assert!(
                rewind.rewind_to(&assets, 2).is_none(),
                "ordinary rewind must not reinterpret recorded speech facts"
            );
            if !dense_checkpoint {
                rewind.clear_recent_checkpoints();
            }
            incoming
                .send(NetEvent::Input {
                    server_frame: 2,
                    origin_frame: 0,
                    target_frame: 0,
                    input: PlayerInput::new(PlayerId::HOST, PlayerCommand::CrouchDown),
                })
                .unwrap();
            let mut pending =
                super::super::runtime::reconciliation::NetworkReconciliation::default();
            let drain = drain_net_inputs(
                &mut host,
                &mut manager,
                2,
                &mut pending,
                &mut assets,
                &mut rewind,
            )
            .expect("peer can recover from rejected predicted history");
            assert!(!host.transport.reconnecting());
            assert!(drain.rollback.is_some());
            assert!(drain.admission_events.is_empty());
            assert!(outgoing.try_recv().is_err());
            assert!(
                rewind.paused_inputs_for(1)[0]
                    .external_facts
                    .sound_boundary
                    .is_none()
            );
            assert!(
                rewind
                    .frame_for(1)
                    .unwrap()
                    .external_facts
                    .sound_boundary
                    .is_none()
            );
            let replayed = rewind
                .rewind_to(&assets, 2)
                .expect("corrected history supports strict replay without another correction");
            assert_eq!(
                replayed.encode_native_snapshot(),
                manager.engine.encode_native_snapshot()
            );
        }
    }

    #[test]
    fn late_terminal_command_stops_predicted_hourglasses_after_mission_exit() {
        use robin_engine::engine::SimulationFrameInput;
        for dense_checkpoint in [false, true] {
            let (_, mut manager, mut assets, _, _) = network_drain_fixture();
            use robin_engine::element::{ActorPc, Entity, PcData};
            std::sync::Arc::make_mut(&mut std::sync::Arc::make_mut(&mut assets).profile_manager)
                .characters
                .push(Default::default());
            manager.engine.test_add_entity(Entity::Pc(ActorPc {
                element: Default::default(),
                actor: Default::default(),
                human: Default::default(),
                pc: PcData {
                    life_points: 100,
                    forbidden_expressions: vec![(14, 75)],
                    ..Default::default()
                },
            }));
            manager.engine.test_set_mission_flags(false, false, true);
            let mut expected = manager.engine.clone();
            let quit = PlayerInput::new(PlayerId::HOST, PlayerCommand::QuitMissionRequested);
            let mut rewind = RewindBuffer::new();
            for frame in 0..3 {
                rewind.begin_frame(frame, &manager.engine);
                let input = SimulationFrameInput {
                    simulation_body_allowed: false,
                    ..Default::default()
                };
                manager
                    .engine
                    .advance_frame(&assets, input.clone())
                    .unwrap();
                rewind.end_frame_input(input);
                let authoritative = if frame == 0 {
                    SimulationFrameInput::new(vec![quit.clone().into()])
                } else {
                    SimulationFrameInput::default().with_hourglass(false)
                };
                expected.advance_frame(&assets, authoritative).unwrap();
            }
            assert!(rewind.splice_late_input(0, quit));
            let corrected = if dense_checkpoint {
                rewind_from_recent_timeline_history(
                    3,
                    &assets,
                    &mut rewind,
                    0,
                    1,
                    &mut Vec::new(),
                    true,
                )
                .unwrap()
                .0
            } else {
                rewind.clear_recent_checkpoints();
                rewind
                    .rewind_to_corrected_observe(
                        &assets,
                        3,
                        |engine, frame| {
                            super::super::tick::reconstruct_live_sound_boundary(
                                engine, &assets, frame, true,
                            )
                        },
                        |_, _| {},
                    )
                    .unwrap()
            };
            let restored =
                Engine::decode_native_snapshot(&corrected.encode_native_snapshot()).unwrap();
            assert_eq!(
                restored.mission().terminal_outcome,
                Some(robin_engine::game_operation::GameCode::LevelSucceeded)
            );
            assert_eq!(
                robin_engine::replay::state_hash(&corrected),
                robin_engine::replay::state_hash(&expected)
            );
        }
    }

    #[test]
    fn late_input_rewind_drains_pending_future_inputs_for_the_target_frame() {
        use robin_engine::engine::{EngineStateRequest, SimulationFrameInput};

        // H38/H41 (the D24 residual): the peer predicts frame 2 as empty. Two
        // replicated commands target frame 2 — the host's `late` (which arrives
        // one frame late, after the peer is already at frame 3) and seat 2's
        // `pending` (which arrived while frame 2 was still in the local future,
        // so it sits in `NetworkReconciliation::pending_inputs`). The late input
        // forces a rollback that reconstructs frame 2 from the rewind buffer's
        // command log. Without draining the still-pending future input for that
        // frame first, the reconstruction drops seat 2's command and the seats
        // diverge at the next hash boundary.
        let (mut host, mut manager, mut assets, incoming, _outgoing) = network_drain_fixture();
        let late = PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::ChangeState(EngineStateRequest::ZoomingUp),
        );
        let pending = PlayerInput::new(PlayerId(2), PlayerCommand::SetLockAlt(true));

        // `expected` is a seat that applied both commands on their target frame.
        let mut expected = manager.engine.clone();
        let mut rewind = RewindBuffer::new();
        for frame in 0..3 {
            rewind.begin_frame(frame, &manager.engine);
            let input = SimulationFrameInput::default();
            manager
                .engine
                .advance_frame(&assets, input.clone())
                .unwrap();
            rewind.end_frame_input(input);
            let authoritative = if frame == 2 {
                SimulationFrameInput::new(vec![late.clone().into(), pending.clone().into()])
            } else {
                SimulationFrameInput::default()
            };
            expected.advance_frame(&assets, authoritative).unwrap();
        }
        assert_ne!(
            robin_engine::replay::state_hash(&manager.engine),
            robin_engine::replay::state_hash(&expected),
            "the empty prediction must diverge before the late input arrives"
        );

        // Seat 2's command for frame 2 is still a pending future input.
        let mut network = super::super::runtime::reconciliation::NetworkReconciliation::default();
        network
            .queue_input(robin_engine::replay::TimelineFrame::from_wire(2), pending)
            .unwrap();
        // The host's command for frame 2 arrives one frame late and triggers the
        // rollback reconstruction of frame 2.
        incoming
            .send(NetEvent::Input {
                server_frame: 3,
                origin_frame: 2,
                target_frame: 2,
                input: late,
            })
            .unwrap();

        let drain = drain_net_inputs(
            &mut host,
            &mut manager,
            3,
            &mut network,
            &mut assets,
            &mut rewind,
        )
        .expect("peer reconstructs the late frame");

        assert!(drain.rollback.is_some());
        assert!(!host.transport.reconnecting());
        assert_eq!(
            robin_engine::replay::state_hash(&manager.engine),
            robin_engine::replay::state_hash(&expected),
            "the reconstructed frame must include the still-pending future input"
        );
        assert!(
            network
                .take_inputs(robin_engine::replay::TimelineFrame::from_wire(2))
                .is_empty(),
            "the still-pending future input for the target frame must be drained"
        );
    }

    #[test]
    fn late_speech_command_resolves_at_previously_silent_boundary() {
        use robin_engine::engine::{
            SimulationFrameInput, SpeechTimingCatalog, SpeechTimingGroup, SpeechTimingVariant,
        };
        use std::sync::Arc;
        for dense_checkpoint in [false, true] {
            let (_, mut manager, mut assets, _, _) = network_drain_fixture();
            let pc = crate::host::test_support::add_pc_with_status(
                &mut manager.engine,
                10.0,
                10.0,
                robin_engine::element::Posture::Upright,
                true,
                100,
            );
            let assets_mut = Arc::make_mut(&mut assets);
            Arc::make_mut(&mut assets_mut.profile_manager).characters =
                vec![robin_engine::profiles::CharacterProfile {
                    exclamation_id: 0x5742_0000,
                    ..Default::default()
                }];
            assets_mut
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
                .unwrap();
            let mut rewind = RewindBuffer::new();
            for frame in 0..2 {
                rewind.begin_frame(frame, &manager.engine);
                // Keep the synthetic PC out of world ticking; speech commands and
                // sound boundary admission still run through the production engine.
                let input = SimulationFrameInput {
                    simulation_body_allowed: false,
                    ..Default::default()
                };
                manager
                    .engine
                    .advance_frame(&assets, input.clone())
                    .unwrap();
                rewind.end_frame_input(input);
            }
            assert!(rewind.splice_late_input(
                0,
                PlayerInput::new(
                    PlayerId::HOST,
                    PlayerCommand::HeroSpeak {
                        pc_id: pc,
                        expression: 14
                    }
                )
            ));
            if !dense_checkpoint {
                rewind.clear_recent_checkpoints();
            }
            let corrected = if dense_checkpoint {
                rewind_from_recent_timeline_history(
                    2,
                    &assets,
                    &mut rewind,
                    0,
                    1,
                    &mut Vec::new(),
                    true,
                )
                .unwrap()
                .0
            } else {
                rewind
                    .rewind_to_corrected_observe(
                        &assets,
                        2,
                        |engine, frame| {
                            super::super::tick::reconstruct_live_sound_boundary(
                                engine, &assets, frame, true,
                            )
                        },
                        |_, _| {},
                    )
                    .unwrap()
            };
            let speech = rewind
                .frame_for(1)
                .unwrap()
                .external_facts
                .sound_boundary
                .as_ref()
                .expect("late speech gains a boundary even when prediction was silent");
            assert_eq!(speech.resolutions.len(), 1);
            assert_eq!(speech.resolutions[0].actor_id, pc.index());
            assert_eq!(speech.resolutions[0].duration_frames, 25);
            assert!(corrected.sound_sim().pending_exclamations.is_empty());
            let replayed = rewind.rewind_to(&assets, 2).unwrap();
            assert_eq!(
                replayed.encode_native_snapshot(),
                corrected.encode_native_snapshot()
            );
        }
    }

    #[test]
    fn failed_history_rebuild_does_not_publish_partial_facts_or_checkpoints() {
        use robin_engine::engine::{ExternalFacts, SimulationFrameInput, SoundBoundary};
        for dense_checkpoint in [false, true] {
            let (_host, manager, assets, _incoming, _outgoing) = network_drain_fixture();
            let mut rewind = RewindBuffer::new();
            for frame in 0..2 {
                rewind.begin_frame(frame, &manager.engine);
                rewind.end_frame_input(SimulationFrameInput::default().with_external_facts(
                    ExternalFacts::default().with_sound_boundary(SoundBoundary::live(Vec::new())),
                ));
            }
            for frame in 1..=3 {
                rewind.checkpoint_recent(frame, &manager.engine);
            }
            let before = serde_json::to_value(rewind.frame_for(1)).unwrap();
            // Frame 2 is missing. Frame 1's empty live sound boundary would be
            // removed on success, but neither tier may publish a partial rebuild.
            if dense_checkpoint {
                assert!(
                    rewind_from_recent_timeline_history(
                        3,
                        &assets,
                        &mut rewind,
                        1,
                        1,
                        &mut Vec::new(),
                        true,
                    )
                    .is_none()
                );
            } else {
                rewind.begin_session();
                assert!(
                    rewind
                        .rewind_to_corrected_observe(
                            &assets,
                            3,
                            |engine, frame| super::super::tick::reconstruct_live_sound_boundary(
                                engine, &assets, frame, true,
                            ),
                            |_, _| {}
                        )
                        .is_none()
                );
            }
            assert_eq!(serde_json::to_value(rewind.frame_for(1)).unwrap(), before);
            for frame in 2..=3 {
                assert!(
                    rewind
                        .restore_recent(&assets, frame, RestorePolicy::Exact)
                        .is_some()
                );
            }
        }
    }
}
