//! Deterministic integration coverage across mission ingress, effect admission,
//! presentation batches and modal authority. Only socket delivery and rendering
//! are substituted: each peer owns real session channels, timeline and engine.
//! The default tests need no threads, sleeps, game data or network services.
//! The ignored authored-mission test additionally requires full game data.
//!
//! # Tier-0 fault/soak harness (`soak_*` tests)
//!
//! `Link` generalizes from a modal-only FIFO into a fault-injecting transport
//! for the full `NetEvent`/`NetOutbound` surface while keeping the legacy
//! modal API (`capture`/`pump`/`reconnect`, duplicate-on-deliver) byte-for-byte
//! in behavior when faults are disabled. Fault model (seeded `fastrand`, no
//! wall clock):
//!
//! - Production QUIC is reliable and ordered per stream, so faults are modeled
//!   at the `NetEvent` layer where production recovery actually lives:
//!   control lane (BeginSim, snapshots, transitions, coop-pause) gets delay
//!   only — never drop/reorder — which is why BeginSim-before-snapshot (a
//!   documented Fatal ordering) cannot occur: both ride one FIFO-clamped
//!   lane. Modal lane gets delay + duplication (the modal session dedups by
//!   instance; existing tests prove it). Gameplay lane (`Input`) gets delay
//!   (= reorder, recovered by the target-frame queue / late-input rollback),
//!   duplication and loss; loss/duplication that diverges is *loss-with-
//!   reconnect*: the harness takes the production snapshot-reconnect path and
//!   asserts bounded recovery. Advisory lane (statehash/latency/chat/cursor)
//!   gets drop/dup/delay freely; hashes are also compared directly.
//! - One pump = one capture+deliver+drain cycle. In the soak loop a pump is
//!   a frame step; modal/reconnect/settle phases pump without stepping.
//! - Invariants per run: `state_hash` equality at every 25-frame boundary
//!   after deliveries settle (an unexplained mismatch with no recorded
//!   gameplay fault in the segment is a production bug, not a modeled fault),
//!   modal occurrences exactly once per peer, seats/selection preserved
//!   across reconnects, no drain `Err` (Fatal/DESYNC recovery surfaces).
//!
//! Adding a scenario: pick a seed (or a `FaultConfig`), reuse `run_soak` —
//! scripted commands are a pure function of frame number, faults are a pure
//! function of the seed, so a failure reproduces from `(seed, config)` alone.

use super::drain_mission_network;
use crate::game_session::replay_init::ReplayAndRollback;
use crate::game_session::runtime::{FrameContract, TimelineFrame, TimelineRuntime};
use crate::game_session::session_policy::{ModalBatchState, take_next_scripted_batch};
use crate::host::{Host, HostTransport};
use crate::ingame_menu::modal_net::{ModalDismissalGate, ModalNet};
use crate::multiplayer::NetChannels;
use crate::rewind::RewindBuffer;
use robin_engine::engine::{HostEffects, LevelAssets, SimulationFrameInput};
use robin_engine::engine_manager::EngineManager;
use robin_engine::multiplayer::{
    INPUT_DELAY_FRAMES, ModalDecision, ModalInstanceId, ModalRecoveryState, MultiplayerSessionId,
    NetEvent, NetMsg, NetOutbound,
};
use robin_engine::player_command::{DialogResult, ModalKind, PlayerCommand, PlayerId, PlayerInput};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};

const RESTORED_FRAME: u32 = 133;

struct Peer {
    host: Host,
    manager: EngineManager,
    assets: Arc<LevelAssets>,
    timeline: TimelineRuntime,
    incoming: mpsc::Sender<NetEvent>,
    outgoing: mpsc::Receiver<NetOutbound>,
    batch: Option<ModalBatchState<ModalKind>>,
    visible: Option<(ModalInstanceId, ModalKind)>,
    gate: ModalDismissalGate,
    opened: Vec<(ModalInstanceId, ModalKind)>,
    completed: Vec<(ModalInstanceId, ModalKind)>,
}

impl Peer {
    fn new(seat: PlayerId) -> Self {
        Self::new_at(seat, RESTORED_FRAME)
    }

    fn new_at(seat: PlayerId, frame: u32) -> Self {
        let is_host = seat == PlayerId::HOST;
        let (mut engine, assets) = robin_engine::test_support::fresh_engine_sized(640.0, 480.0);
        if is_host {
            engine.test_set_frame_counter(frame);
        }
        let (net, incoming, outgoing, _, _) = NetChannels::new();
        net.install_session_id(MultiplayerSessionId([83; 32]))
            .unwrap();
        net.set_modal_player_count(2);
        net.set_modal_player_names(vec!["Desktop".into(), "Laptop".into()]);
        net.publish_frame(if is_host { frame } else { 0 });
        let mut host = Host::scratch(640.0, 480.0);
        if is_host {
            host.effects
                .bind_modal_session(net.modal_effect_admission());
        } else {
            host.effects.bind_remote_modal_session();
        }
        host.transport = HostTransport::test_session(net, seat);
        let mut timeline = TimelineRuntime::new(
            ReplayAndRollback {
                recording_control: Arc::<crate::replay_service::ReplayService>::default()
                    .recording(),
                recorder: None,
                player: None,
                rollback_checker: None,
                rewind_buffer: RewindBuffer::new(),
                start_paused: false,
            },
            FrameContract::Graphical,
            true,
            is_host,
        );
        if is_host {
            timeline.adopt_frame(TimelineFrame::from_wire(frame));
        }
        Self {
            host,
            manager: EngineManager::new(engine),
            assets: Arc::new(assets),
            timeline,
            incoming,
            outgoing,
            batch: None,
            visible: None,
            gate: ModalDismissalGate::default(),
            opened: Vec::new(),
            completed: Vec::new(),
        }
    }

    fn net(&self) -> &NetChannels {
        self.host.transport.net().unwrap()
    }

    /// Model the host transport publishing the seats it released into this
    /// session's simulation (`multiplayer/native/server.rs`,
    /// `ServerPeers::publish_session_seats`). This harness substitutes socket
    /// delivery, so the publication that delivery performs happens here; the
    /// server tests prove the production caller and its seat set.
    fn publish_simulation_seats(&self, mask: u32) {
        self.net().session_seats().publish(mask);
    }

    fn drain(&mut self) -> bool {
        let result = drain_mission_network(
            &mut self.timeline,
            &mut self.host,
            &mut self.manager,
            &mut self.assets,
            false,
            u64::MAX,
        )
        .expect("mission ingress must accept the scheduled control messages");
        assert!(
            result.inputs.is_empty(),
            "story control must not fabricate gameplay input"
        );
        result.pause_simulation
    }

    /// A renderer-free surface adapter using the same batch and dismissal gate
    /// as interactive play. Surface polling can stop while ingress keeps running.
    fn draw(&mut self) {
        if self.batch.as_ref().is_none_or(ModalBatchState::is_empty) {
            self.batch = take_next_scripted_batch(&mut self.host.effects, false)
                .map(|(_, items)| ModalBatchState::new(items));
        }
        if self.visible.is_none()
            && let Some(kind) = self
                .batch
                .as_mut()
                .and_then(|batch| batch.start_next(Clone::clone))
        {
            let instance = self
                .net()
                .present_modal(&kind, self.host.transport.local_seat() == PlayerId::HOST)
                .unwrap();
            self.opened.push((instance, kind.clone()));
            self.visible = Some((instance, kind));
            self.gate = ModalDismissalGate::default();
        }
        let Some((_, kind)) = &self.visible else {
            return;
        };
        let net = ModalNet::new(
            self.host.transport.net().unwrap(),
            kind.clone(),
            self.host.transport.local_seat() == PlayerId::HOST,
        );
        if let Some(result) = self.gate.poll(Some(&net)) {
            self.finish(result);
        }
    }

    fn click(&mut self) {
        let (_, kind) = self
            .visible
            .as_ref()
            .expect("cannot acknowledge an unseen scroll");
        let net = ModalNet::new(
            self.host.transport.net().unwrap(),
            kind.clone(),
            self.host.transport.local_seat() == PlayerId::HOST,
        );
        if let Some(result) = self.gate.request(DialogResult::Completed, Some(&net)) {
            self.finish(result);
        }
    }

    fn finish(&mut self, result: DialogResult) {
        assert_eq!(result, DialogResult::Completed);
        let (instance, kind) = self.visible.take().unwrap();
        self.batch.as_mut().unwrap().finish(&kind, result);
        self.completed.push((instance, kind));
    }

    fn emit(&mut self, kinds: &[ModalKind]) {
        let mut effects = HostEffects::default();
        effects.modals.extend_from_slice(kinds);
        self.host.apply_side_effects(effects);
    }

    /// Tier-0 soak drain: like [`Peer::drain`] but returns the inputs due at
    /// the current frame instead of asserting there are none, so the soak
    /// loop can stage them into the engine tick exactly as the live driver
    /// stages `drain.inputs` into its frame. Errors are returned (not
    /// panicked) so the harness can classify Fatal vs. modeled recovery.
    fn drain_soak(&mut self) -> Result<(Vec<PlayerInput>, bool, bool, Vec<String>), String> {
        drain_mission_network(
            &mut self.timeline,
            &mut self.host,
            &mut self.manager,
            &mut self.assets,
            false,
            u64::MAX,
        )
        .map(|result| {
            (
                result.inputs,
                result.rewrote_sim_state,
                result.rollback.is_some(),
                result
                    .admission_events
                    .iter()
                    .map(|event| format!("{event:?}"))
                    .collect(),
            )
        })
        .map_err(|error| error.to_string())
    }

    /// Queue one local command on the wire (`NetOutbound::Input`), the same
    /// publication the live dispatch path performs. Recording waits for the
    /// server echo, which `Link::capture_faulted` stamps and broadcasts.
    fn issue_soak(&mut self, command: PlayerCommand) {
        self.net().publish_frame(self.timeline.frame_number());
        self.net()
            .send_input(command)
            .expect("local input channel open");
    }

    /// Advance one authoritative frame: journal the frame in the timeline
    /// rewind history (so late-input rollback can reconstruct it), tick the
    /// real engine with the drained inputs, fold host side effects, commit
    /// history, then advance the timeline cursor. Mirrors the live driver's
    /// begin/advance/commit ordering.
    fn step_soak(&mut self, inputs: Vec<PlayerInput>) {
        let frame = self.timeline.frame_number();
        let frame_input = SimulationFrameInput::from_player_inputs(inputs);
        self.timeline
            .begin_history_frame(frame, &self.manager.engine);
        let output = self
            .manager
            .engine
            .advance_frame(&self.assets, frame_input.clone())
            .expect("synthetic engine frame must advance");
        self.host.apply_side_effects(output.events);
        self.host.apply_side_effects(output.post_boundary_events);
        if let Some(events) = output.post_initialize_events {
            self.host.apply_side_effects(events);
        }
        self.timeline
            .history_mut()
            .commit(frame_input, &self.manager.engine);
        self.timeline.advance_frame();
    }
}

/// Delivery lane of a [`NetEvent`] for fault purposes. See the module doc
/// for the modeling rationale per lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// BeginSim, snapshots, snapshot transitions, coop-pause: delay only,
    /// FIFO-clamped per direction. QUIC's ordered reliable stream means a
    /// BeginSim can never overtake the snapshot that precedes it, so the
    /// documented Fatal ordering is excluded by construction here.
    Control,
    /// ModalProgress/Decision/Proposal: delay + duplication, FIFO-clamped.
    Modal,
    /// Broadcast inputs: delay (hence reorder), duplication, loss-with-
    /// reconnect. Reorder is recovered by target-frame queuing and the
    /// late-input rollback journal.
    Gameplay,
    /// StateHash, latency, chat notes, cursors: drop/dup/delay freely.
    Advisory,
}

fn lane_of(event: &NetEvent) -> Lane {
    match event {
        NetEvent::Input { .. } => Lane::Gameplay,
        NetEvent::ModalProgress(_)
        | NetEvent::ModalDecision(_)
        | NetEvent::ModalProposal { .. } => Lane::Modal,
        NetEvent::PeerStateHash(_)
        | NetEvent::Latency { .. }
        | NetEvent::Note(_)
        | NetEvent::TeammateCursor { .. } => Lane::Advisory,
        NetEvent::BeginSim { .. }
        | NetEvent::InitialSnapshot { .. }
        | NetEvent::PrepareSnapshotTransition { .. }
        | NetEvent::CommitSnapshotTransition { .. }
        | NetEvent::CoopPauseDecision(_)
        | NetEvent::CoopPauseAck { .. }
        | NetEvent::AssignedLocalSeat(_)
        | NetEvent::Disconnected
        | NetEvent::Reconnected
        | NetEvent::MissionConfig { .. }
        | NetEvent::ContentOffer(_)
        | NetEvent::ContentChunk(_)
        | NetEvent::Fatal(_) => Lane::Control,
    }
}

/// Seeded fault parameters for one soak run. Pure function of the seed (see
/// [`soak_fault_config`]); seed 0 is the zero-fault baseline.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FaultConfig {
    control_delay_max_pumps: u32,
    gameplay_delay_max_pumps: u32,
    gameplay_drop_pct: f64,
    gameplay_dup_pct: f64,
    advisory_drop_pct: f64,
    modal_dup_pct: f64,
}

impl FaultConfig {
    const ZERO: Self = Self {
        control_delay_max_pumps: 0,
        gameplay_delay_max_pumps: 0,
        gameplay_drop_pct: 0.0,
        gameplay_dup_pct: 0.0,
        advisory_drop_pct: 0.0,
        modal_dup_pct: 0.0,
    };
}

struct ScheduledEvent {
    event: NetEvent,
    deliver_at_pump: u64,
    seq: u64,
    duplicate: bool,
}

/// Fault-injection state: seeded RNG, pump clock, scheduled queues and the
/// loss/duplication ledger the soak invariants attribute divergences to.
struct FaultState {
    config: FaultConfig,
    rng: fastrand::Rng,
    pump: u64,
    seq: u64,
    to_host: Vec<ScheduledEvent>,
    to_client: Vec<ScheduledEvent>,
    /// Per-direction FIFO floors for Control/Modal lanes (index by lane).
    floor_to_host: [u64; 4],
    floor_to_client: [u64; 4],
    dropped_gameplay: u64,
    duplicated_gameplay: u64,
    dropped_advisory: u64,
    delivered: u64,
    /// Target frames of gameplay inputs lost or duplicated since the last
    /// reconnect. A fault targeting frame T can only explain a hash
    /// mismatch at boundaries after T, so boundary attribution compares
    /// these against the last verified-equal boundary frame instead of a
    /// wall-of-pumps segment window (a drop counted just before a boundary
    /// manifests at the following one).
    fault_targets: Vec<u32>,
    /// Server-internal publications with no `NetEvent` representation
    /// (content admission, snapshot-transition acks, host-only refusals):
    /// counted here, delivered nowhere, exactly as production routes them
    /// to server state instead of a peer event stream.
    ledgered: u64,
    /// A `ReconnectForSnapshot`/`ReconnectAllForSnapshot` publication was
    /// captured; the soak loop performs the modeled reconnect.
    reconnect_requested: bool,
}

impl FaultState {
    fn new(config: FaultConfig, seed: u64) -> Self {
        Self {
            config,
            rng: fastrand::Rng::with_seed(seed ^ 0x4641_554C_5454_3A30),
            pump: 0,
            seq: 0,
            to_host: Vec::new(),
            to_client: Vec::new(),
            floor_to_host: [0; 4],
            floor_to_client: [0; 4],
            dropped_gameplay: 0,
            duplicated_gameplay: 0,
            dropped_advisory: 0,
            delivered: 0,
            fault_targets: Vec::new(),
            ledgered: 0,
            reconnect_requested: false,
        }
    }

    fn reset_segment(&mut self) {
        self.fault_targets.clear();
    }

    /// Whether any recorded gameplay fault can explain a mismatch at
    /// boundary `now` given the last verified-equal boundary `verified`.
    fn explains_mismatch(&self, verified: u32, now: u32) -> bool {
        self.fault_targets
            .iter()
            .any(|&target| target >= verified && target < now)
    }
}

/// Ordered delivery in each direction, with explicit delay, duplication and
/// disconnection. The production recovery cache retains what was sent even if
/// its final delivery was lost. No replacement implementation of modal consensus.
///
/// With faults enabled ([`Link::enable_faults`]) `capture` routes the full
/// `NetOutbound` surface through the seeded fault queues instead; the legacy
/// FIFO fields above stay untouched and drive the modal tests exactly as
/// before.
#[derive(Default)]
struct Link {
    to_host: VecDeque<NetEvent>,
    to_client: VecDeque<NetEvent>,
    recovery: ModalRecoveryState,
    decisions: Vec<ModalDecision>,
    started: bool,
    faults: Option<FaultState>,
}

impl Link {
    fn capture(&mut self, host: &Peer, client: &Peer) {
        if self.faults.is_some() {
            self.capture_faulted(host, client);
            return;
        }
        for message in host.outgoing.try_iter() {
            let event = match message {
                NetOutbound::ModalProgress(progress) => {
                    self.recovery.observe_progress(progress.clone());
                    NetEvent::ModalProgress(progress)
                }
                NetOutbound::ModalDecision(decision) => {
                    assert!(
                        !self
                            .decisions
                            .iter()
                            .any(|old| old.instance == decision.instance
                                && old.kind == decision.kind),
                        "host published the same completion twice"
                    );
                    self.recovery.observe_decision(decision.clone());
                    self.decisions.push(decision.clone());
                    NetEvent::ModalDecision(decision)
                }
                other => panic!("unexpected host output {other:?}"),
            };
            self.to_client.push_back(event);
        }
        for message in client.outgoing.try_iter() {
            match message {
                NetOutbound::ModalProposal(proposal) => {
                    self.to_host.push_back(NetEvent::ModalProposal {
                        from: PlayerId(1),
                        proposal,
                    })
                }
                NetOutbound::ReadyToSim { frame } => {
                    assert_eq!(frame, host.timeline.frame_number());
                    let begin = NetEvent::BeginSim {
                        frame,
                        start_epoch_ms: 0,
                    };
                    if !self.started {
                        self.to_host.push_back(begin.clone());
                        self.started = true;
                    }
                    self.to_client.push_back(begin);
                }
                other => panic!("unexpected client output {other:?}"),
            }
        }
    }

    fn deliver(queue: &mut VecDeque<NetEvent>, peer: &Peer, duplicate: bool) {
        if let Some(event) = queue.pop_front() {
            if duplicate
                && matches!(
                    event,
                    NetEvent::ModalProgress(_)
                        | NetEvent::ModalDecision(_)
                        | NetEvent::ModalProposal { .. }
                )
            {
                peer.incoming.send(event.clone()).unwrap();
            }
            peer.incoming.send(event).unwrap();
        }
    }

    fn pump(&mut self, host: &mut Peer, client: &mut Peer, duplicate: bool) {
        self.capture(host, client);
        Self::deliver(&mut self.to_host, host, duplicate);
        Self::deliver(&mut self.to_client, client, duplicate);
        host.drain();
        client.drain();
    }

    fn reconnect(&mut self, host: &Peer, client: &mut Peer) {
        self.capture(host, client);
        self.to_host.clear();
        self.to_client.clear();
        client.incoming.send(NetEvent::Disconnected).unwrap();
        assert!(client.drain(), "disconnected mission must hold simulation");
        client.incoming.send(NetEvent::Reconnected).unwrap();
        client
            .incoming
            .send(NetEvent::InitialSnapshot {
                frame: RESTORED_FRAME,
                engine_bytes: host.manager.engine.encode_native_snapshot(),
                assets_digest: host.assets.assets_digest(None),
            })
            .unwrap();
        for message in self.recovery.messages() {
            self.to_client.push_back(match message {
                NetMsg::ModalProgress(progress) => NetEvent::ModalProgress(progress),
                NetMsg::ModalDecision(decision) => NetEvent::ModalDecision(decision),
                other => panic!("unexpected recovery message {other:?}"),
            });
        }
        client.drain(); // Production reconnect hook must retransmit a lost ACK.
    }

    // ── Tier-0 fault-injecting transport ──────────────────────────

    fn enable_faults(&mut self, config: FaultConfig, seed: u64) {
        assert!(self.faults.is_none(), "faults enabled twice");
        self.faults = Some(FaultState::new(config, seed));
    }

    fn faults(&self) -> &FaultState {
        self.faults.as_ref().expect("faults enabled")
    }

    fn faults_mut(&mut self) -> &mut FaultState {
        self.faults.as_mut().expect("faults enabled")
    }

    /// Mirror of production `bounded_input_target_frame`
    /// (`multiplayer/native/server_protocol.rs`): the server stamp is the
    /// authoritative target every seat applies identically.
    fn stamp_target(server_frame: u32, origin_frame: u32) -> u32 {
        let ceiling = server_frame
            .saturating_add(INPUT_DELAY_FRAMES)
            .saturating_add(250);
        server_frame
            .max(origin_frame)
            .saturating_add(INPUT_DELAY_FRAMES)
            .min(ceiling)
    }

    /// Schedule one event in one direction. `local_loopback` marks the
    /// host-process echo of the host's own publication (production delivers
    /// it on an in-process channel, so no network fault applies).
    fn schedule(&mut self, to_client: bool, local_loopback: bool, event: NetEvent) {
        let state = self.faults_mut();
        state.seq += 1;
        let seq = state.seq;
        let lane = lane_of(&event);
        let duplicate = if local_loopback {
            false
        } else {
            match lane {
                Lane::Control => false,
                Lane::Modal => state.rng.f64() < state.config.modal_dup_pct,
                Lane::Gameplay => {
                    if state.rng.f64() < state.config.gameplay_drop_pct {
                        state.dropped_gameplay += 1;
                        if let NetEvent::Input { target_frame, .. } = &event {
                            state.fault_targets.push(*target_frame);
                            if std::env::var_os("SOAK_TRACE").is_some() {
                                eprintln!(
                                    "soak FAULT DROP to_client={to_client} target={target_frame} event={event:?}"
                                );
                            }
                        }
                        return;
                    }
                    state.rng.f64() < state.config.gameplay_dup_pct
                }
                Lane::Advisory => {
                    if state.rng.f64() < state.config.advisory_drop_pct {
                        state.dropped_advisory += 1;
                        return;
                    }
                    state.rng.f64() < 0.1
                }
            }
        };
        if lane == Lane::Gameplay && duplicate {
            state.duplicated_gameplay += 1;
            if let NetEvent::Input { target_frame, .. } = &event {
                state.fault_targets.push(*target_frame);
                if std::env::var_os("SOAK_TRACE").is_some() {
                    eprintln!(
                        "soak FAULT DUP to_client={to_client} target={target_frame} event={event:?}"
                    );
                }
            }
        }
        let delay = if local_loopback {
            0
        } else {
            match lane {
                Lane::Control | Lane::Modal => {
                    state.rng.u32(0..=state.config.control_delay_max_pumps)
                }
                Lane::Gameplay | Lane::Advisory => {
                    state.rng.u32(0..=state.config.gameplay_delay_max_pumps)
                }
            }
        };
        let mut deliver_at = state.pump + u64::from(delay);
        if matches!(lane, Lane::Control | Lane::Modal) {
            let floors = if to_client {
                &mut state.floor_to_client
            } else {
                &mut state.floor_to_host
            };
            let slot = &mut floors[lane as usize];
            deliver_at = deliver_at.max(*slot);
            *slot = deliver_at;
        }
        let scheduled = ScheduledEvent {
            event,
            deliver_at_pump: deliver_at,
            seq,
            duplicate,
        };
        if to_client {
            state.to_client.push(scheduled);
        } else {
            state.to_host.push(scheduled);
        }
    }

    /// Deliver every event whose pump has come due, in (due pump, capture
    /// order). Duplication sends the extra copy first, as the legacy modal
    /// path does. Returns how many events were delivered.
    fn deliver_due(&mut self, host: &Peer, client: &Peer) -> usize {
        let mut delivered = 0usize;
        for to_client in [false, true] {
            let state = self.faults_mut();
            let queue = if to_client {
                &mut state.to_client
            } else {
                &mut state.to_host
            };
            let pump = state.pump;
            let mut due: Vec<ScheduledEvent> = Vec::new();
            let mut pending: Vec<ScheduledEvent> = Vec::with_capacity(queue.len());
            for item in queue.drain(..) {
                if item.deliver_at_pump <= pump {
                    due.push(item);
                } else {
                    pending.push(item);
                }
            }
            *queue = pending;
            due.sort_by_key(|item| (item.deliver_at_pump, item.seq));
            let peer = if to_client { client } else { host };
            for item in due {
                if item.duplicate {
                    peer.incoming.send(item.event.clone()).unwrap();
                }
                peer.incoming.send(item.event).unwrap();
                delivered += 1;
            }
        }
        self.faults_mut().delivered += delivered as u64;
        delivered
    }

    fn fault_queues_empty(&self) -> bool {
        let state = self.faults();
        state.to_host.is_empty() && state.to_client.is_empty()
    }

    /// Connection drop: everything in flight dies with the old connection.
    fn clear_scheduled(&mut self) {
        let state = self.faults_mut();
        state.to_host.clear();
        state.to_client.clear();
    }

    /// Full-surface capture for the faulted transport. Each outbound maps
    /// to the `NetEvent` production's server/client dispatch would deliver
    /// (see module doc); publications production refuses or keeps in server
    /// state are ledgered, never fabricated into a peer event.
    fn capture_faulted(&mut self, host: &Peer, client: &Peer) {
        self.faults_mut().pump += 1;
        let server_frame = host.timeline.frame_number();
        let client_seat = client.host.transport.local_seat();
        for message in host.outgoing.try_iter() {
            match message {
                NetOutbound::Input {
                    origin_frame,
                    command,
                } => {
                    let target = Self::stamp_target(server_frame, origin_frame);
                    let input = PlayerInput::new(PlayerId::HOST, command);
                    let event = NetEvent::Input {
                        server_frame,
                        origin_frame,
                        target_frame: target,
                        input,
                    };
                    self.schedule(false, true, event.clone());
                    self.schedule(true, false, event);
                }
                NetOutbound::StateHash(report) => {
                    self.schedule(true, false, NetEvent::PeerStateHash(report));
                }
                NetOutbound::InitialSnapshot {
                    frame,
                    engine_bytes,
                    assets_digest,
                } => {
                    self.schedule(
                        true,
                        false,
                        NetEvent::InitialSnapshot {
                            frame,
                            engine_bytes,
                            assets_digest,
                        },
                    );
                }
                NetOutbound::ReadyToSim { frame } => {
                    let begin = NetEvent::BeginSim {
                        frame,
                        start_epoch_ms: 0,
                    };
                    self.schedule(false, false, begin.clone());
                    self.schedule(true, false, begin);
                }
                NetOutbound::ModalProgress(progress) => {
                    self.recovery.observe_progress(progress.clone());
                    self.schedule(true, false, NetEvent::ModalProgress(progress));
                }
                NetOutbound::ModalDecision(decision) => {
                    assert!(
                        !self
                            .decisions
                            .iter()
                            .any(|old| old.instance == decision.instance
                                && old.kind == decision.kind),
                        "host published the same completion twice"
                    );
                    self.recovery.observe_decision(decision.clone());
                    self.decisions.push(decision.clone());
                    self.schedule(true, false, NetEvent::ModalDecision(decision));
                }
                NetOutbound::CoopPauseDecision(decision) => {
                    self.schedule(true, false, NetEvent::CoopPauseDecision(decision));
                }
                NetOutbound::CoopPauseAck(ack) => {
                    self.schedule(
                        false,
                        true,
                        NetEvent::CoopPauseAck {
                            seat: PlayerId::HOST,
                            ack,
                        },
                    );
                }
                NetOutbound::BeginSnapshotTransition { id, payload } => {
                    self.schedule(
                        true,
                        false,
                        NetEvent::PrepareSnapshotTransition { id, payload },
                    );
                }
                NetOutbound::ReconnectAllForSnapshot { .. } => {
                    self.faults_mut().reconnect_requested = true;
                }
                NetOutbound::ReconnectForSnapshot { player_id, .. } => {
                    if player_id == client_seat {
                        self.faults_mut().reconnect_requested = true;
                    } else {
                        self.faults_mut().ledgered += 1;
                    }
                }
                NetOutbound::Latency { to, nonce, reply } if to == client_seat => {
                    self.schedule(
                        true,
                        false,
                        NetEvent::Latency {
                            from: PlayerId::HOST,
                            nonce,
                            reply,
                        },
                    );
                }
                NetOutbound::Chat { text } => {
                    self.schedule(true, false, NetEvent::Note(format!("Desktop: {text}")));
                }
                NetOutbound::Cursor { seat, state } => {
                    self.schedule(true, false, NetEvent::TeammateCursor { seat, state });
                }
                // Host-only refusals and server-internal state (see ledger
                // doc on FaultState): ModalProposal/StateHash-adjacent
                // client traffic authored by the host, content admission
                // and transition acks the server owns.
                _ => {
                    self.faults_mut().ledgered += 1;
                }
            }
        }
        for message in client.outgoing.try_iter() {
            match message {
                NetOutbound::Input {
                    origin_frame,
                    command,
                } => {
                    let target = Self::stamp_target(server_frame, origin_frame);
                    let input = PlayerInput::new(client_seat, command);
                    let event = NetEvent::Input {
                        server_frame,
                        origin_frame,
                        target_frame: target,
                        input,
                    };
                    self.schedule(false, false, event.clone());
                    self.schedule(true, false, event);
                }
                NetOutbound::ReadyToSim { frame } => {
                    assert_eq!(frame, host.timeline.frame_number());
                    let begin = NetEvent::BeginSim {
                        frame,
                        start_epoch_ms: 0,
                    };
                    self.schedule(false, false, begin.clone());
                    self.schedule(true, false, begin);
                }
                NetOutbound::ModalProposal(proposal) => {
                    self.schedule(
                        false,
                        false,
                        NetEvent::ModalProposal {
                            from: client_seat,
                            proposal,
                        },
                    );
                }
                NetOutbound::CoopPauseAck(ack) => {
                    self.schedule(
                        false,
                        false,
                        NetEvent::CoopPauseAck {
                            seat: client_seat,
                            ack,
                        },
                    );
                }
                NetOutbound::ReconnectForSnapshot { .. }
                | NetOutbound::ReconnectAllForSnapshot { .. } => {
                    self.faults_mut().reconnect_requested = true;
                }
                NetOutbound::Latency { to, nonce, reply } if to == PlayerId::HOST => {
                    self.schedule(
                        false,
                        false,
                        NetEvent::Latency {
                            from: client_seat,
                            nonce,
                            reply,
                        },
                    );
                }
                NetOutbound::Chat { text } => {
                    self.schedule(false, false, NetEvent::Note(format!("Laptop: {text}")));
                }
                NetOutbound::Cursor { seat, state } => {
                    self.schedule(false, false, NetEvent::TeammateCursor { seat, state });
                }
                _ => {
                    self.faults_mut().ledgered += 1;
                }
            }
        }
    }
}

fn pair() -> (Peer, Peer, Link) {
    let mut host = Peer::new(PlayerId::HOST);
    let mut client = Peer::new(PlayerId(1));
    let mut link = Link::default();
    client
        .incoming
        .send(NetEvent::InitialSnapshot {
            frame: RESTORED_FRAME,
            engine_bytes: host.manager.engine.encode_native_snapshot(),
            assets_digest: host.assets.assets_digest(None),
        })
        .unwrap();
    // Model slow mission construction: the host cannot leave its start barrier.
    for _ in 0..20 {
        assert!(host.drain());
        assert_eq!(host.timeline.frame_number(), RESTORED_FRAME);
        assert_eq!(client.timeline.frame_number(), 0);
    }
    for _ in 0..4 {
        link.pump(&mut host, &mut client, false);
    }
    assert!(!host.drain());
    assert_eq!(client.timeline.frame_number(), RESTORED_FRAME);
    assert_eq!(
        robin_engine::replay::state_hash(&host.manager.engine),
        robin_engine::replay::state_hash(&client.manager.engine)
    );
    // `BeginSim` released seat 1 into the mission, so the transport published
    // both seats: a page now awaits the peer.
    host.publish_simulation_seats(0b11);
    (host, client, link)
}

fn assert_settled(host: &mut Peer, client: &mut Peer, link: &mut Link, expected: &[ModalKind]) {
    for _ in 0..16 {
        link.pump(host, client, true);
        host.draw();
        client.draw();
    }
    assert_eq!(
        host.opened, client.opened,
        "both peers must see each exact occurrence once"
    );
    assert_eq!(host.opened, host.completed);
    assert_eq!(client.opened, client.completed);
    assert_eq!(
        host.opened
            .iter()
            .map(|(_, kind)| kind.clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(link.decisions.len(), expected.len());
    assert!(!host.net().story_barrier_pending());
    assert!(!client.net().story_barrier_pending());
    assert!(
        !host.drain(),
        "all acknowledgements release the host simulation barrier"
    );
    assert_eq!(host.timeline.frame_number(), RESTORED_FRAME);
    assert_eq!(client.timeline.frame_number(), RESTORED_FRAME);
    assert_eq!(
        robin_engine::replay::state_hash(&host.manager.engine),
        robin_engine::replay::state_hash(&client.manager.engine)
    );
    client.net().resend_pending_modal_proposals().unwrap();
    assert!(
        client.outgoing.try_recv().is_err(),
        "completed ACKs must not survive recovery"
    );
}

#[test]
fn startup_without_periodic_hash_allows_client_progress() {
    // The host can consume its frame-zero hash before the peer connects. The
    // next hash is unreachable if an early scroll waits for that peer.
    let (mut host, mut client, _) = pair();
    assert!(!host.drain());
    assert!(!client.drain(), "BeginSim must supply the initial clock");
    assert_eq!(
        client.timeline.multiplayer().timing().schedule_frame(),
        Some(RESTORED_FRAME),
        "startup also works away from a periodic hash boundary"
    );
}

#[test]
fn modal_session_delayed_surface_and_delivery_matrix() {
    for dialogue in [false, true] {
        for host_first in [false, true] {
            for delivery_period in [1, 3, 7] {
                for surface_period in [1, 5] {
                    let (mut host, mut client, mut link) = pair();
                    let kind = if dialogue {
                        ModalKind::Dialog { dialog_id: 7 }
                    } else {
                        ModalKind::PopupText { text_id: 17 }
                    };
                    let expected = vec![kind.clone(), kind.clone(), kind.clone()];
                    host.emit(&expected);
                    client.emit(&expected); // Prediction cannot create an extra local surface.
                    assert!(client.host.effects.modals.is_empty());
                    for ordinal in 0..expected.len() {
                        host.draw();
                        let occurrence = host.visible.clone().unwrap();
                        assert_eq!(occurrence.0.occurrence, ordinal as u64 + 1);
                        if host_first {
                            host.click();
                        }
                        // Suspended client: host polling and transport queueing continue.
                        for _ in 0..11 {
                            link.capture(&host, &client);
                            assert!(host.drain());
                            host.draw();
                            assert_eq!(host.completed.len(), ordinal);
                        }
                        for step in 0..256 {
                            if step % delivery_period == 0 {
                                link.pump(&mut host, &mut client, true);
                            } else {
                                host.drain();
                                client.drain();
                            }
                            if step % surface_period == 0 {
                                client.draw();
                            }
                            if client.visible.as_ref() == Some(&occurrence)
                                && !client.gate.is_pending()
                            {
                                if !host_first {
                                    // A peer is not the barrier, so it names
                                    // only the host whose decision it awaits;
                                    // it never names a seat whose participation
                                    // it cannot verify.
                                    assert_eq!(
                                        client.net().modal_waiting_names(occurrence.0, &kind),
                                        ["Desktop"]
                                    );
                                }
                                client.click();
                            }
                            if !host_first
                                && !host.gate.is_pending()
                                && host.net().modal_waiting_names(occurrence.0, &kind)
                                    == ["Desktop"]
                            {
                                host.click();
                            }
                            // Retire this surface, but don't open the next until the next iteration.
                            if host.visible.is_some() {
                                host.draw();
                            }
                            if host.completed.len() > ordinal && client.completed.len() > ordinal {
                                break;
                            }
                        }
                        assert_eq!(
                            host.completed.len(),
                            ordinal + 1,
                            "host stuck: dialogue={dialogue}, host_first={host_first}, delivery={delivery_period}, surface={surface_period}"
                        );
                        assert_eq!(
                            client.completed.len(),
                            ordinal + 1,
                            "client did not retire scroll"
                        );
                    }
                    assert_settled(&mut host, &mut client, &mut link, &expected);
                }
            }
        }
    }
}

#[test]
fn modal_session_catch_up_cannot_skip_an_unacknowledged_scroll() {
    let (mut host, mut client, mut link) = pair();
    let kind = ModalKind::PopupText { text_id: 17 };
    host.emit(std::slice::from_ref(&kind));
    host.draw();
    let instance = host.visible.as_ref().unwrap().0;
    host.click();
    client
        .timeline
        .adopt_frame(TimelineFrame::from_wire(RESTORED_FRAME - 1));
    for _ in 0..8 {
        link.pump(&mut host, &mut client, true);
        client.draw();
    }
    assert!(
        client.opened.is_empty(),
        "future story cannot open before its source boundary"
    );
    assert!(host.completed.is_empty());

    // Catch-up can pass the announcement's exact frame before the UI polls.
    // It must still show the host's outstanding occurrence, not discard it.
    client.timeline.adopt_frame(TimelineFrame::from_wire(704));
    client.drain();
    assert!(
        client.net().story_barrier_pending(),
        "session pauses even before drawing"
    );
    client.draw();
    assert_eq!(client.visible, Some((instance, kind.clone())));
    for _ in 0..32 {
        link.pump(&mut host, &mut client, true);
        host.draw();
        client.draw();
        assert!(
            host.completed.is_empty(),
            "catch-up is not a player acknowledgement"
        );
        assert_eq!(client.opened.len(), 1);
    }
    client.click();
    for _ in 0..8 {
        link.pump(&mut host, &mut client, true);
        host.draw();
        client.draw();
    }
    assert_eq!(host.completed, vec![(instance, kind)]);
    assert_eq!(host.completed, client.completed);
    assert_eq!(link.decisions.len(), 1);
    assert!(!host.net().story_barrier_pending());
    assert!(!client.net().story_barrier_pending());
    assert_eq!(
        host.timeline.frame_number(),
        RESTORED_FRAME,
        "a future client cursor must not force the paused host to advance"
    );
}

#[test]
fn modal_session_reconnect_recovers_lost_ack_and_next_scroll() {
    let (mut host, mut client, mut link) = pair();
    let kind = ModalKind::PopupText { text_id: 17 };
    let expected = [kind.clone(), kind.clone()];
    host.emit(&expected);
    host.draw();
    host.click();
    for _ in 0..4 {
        link.pump(&mut host, &mut client, false);
    }
    client.draw();
    assert!(
        client
            .net()
            .modal_waiting_names(client.visible.as_ref().unwrap().0, &kind)
            .is_empty(),
        "a peer names only the host whose decision it awaits, never itself"
    );
    client.click();
    link.capture(&host, &client);
    assert!(matches!(
        link.to_host.front(),
        Some(NetEvent::ModalProposal { .. })
    ));
    link.reconnect(&host, &mut client); // Lose the queued ACK with the old connection.
    assert!(
        client.gate.is_pending(),
        "recovery must not require a second click"
    );
    let first = client.visible.as_ref().unwrap().0;
    for _ in 0..16 {
        link.pump(&mut host, &mut client, true);
        if host.net().modal_decision(first, &kind).unwrap().is_some() {
            link.capture(&host, &client);
            break;
        }
    }
    assert_eq!(link.decisions.len(), 1);
    assert_eq!(
        client.net().modal_decision(first, &kind).unwrap(),
        None,
        "the first close must still be in flight when the socket is lost"
    );
    host.draw(); // Host consumes the decision while the client surface is stalled.
    host.draw(); // Host opens the next occurrence of the same text.
    assert_eq!(host.visible.as_ref().unwrap().0.occurrence, 2);
    host.click();
    // Lose the close/next-opening stream before the old client widget consumes it.
    // Recovery must retain both the old completion and the new opening.
    link.reconnect(&host, &mut client);
    for _ in 0..16 {
        link.pump(&mut host, &mut client, true);
        client.draw();
        if client.completed.len() == 1 && client.visible.is_some() {
            break;
        }
    }
    assert_eq!(client.completed.len(), 1);
    assert_eq!(client.opened.len(), 2);
    assert_eq!(client.visible, host.visible);
    client.click();
    assert_settled(&mut host, &mut client, &mut link, &expected);
}

#[test]
fn completed_mission_snapshot_commits_the_hosts_campaign_before_rebuilding() {
    use crate::host::{PendingSnapshotTransition, PendingSnapshotTransitionPayload};
    use robin_engine::game_operation::GameCode;
    use robin_engine::multiplayer::SnapshotTransitionPayload;
    for exit_code in [GameCode::LevelSucceeded, GameCode::LevelFailed] {
        let mut host = Peer::new(PlayerId::HOST);
        let mut client = Peer::new(PlayerId(1));
        let bytes = host.manager.engine.encode_native_snapshot();
        let id = host
            .net()
            .begin_campaign_exit_transition(exit_code, bytes.clone())
            .unwrap();
        host.host
            .transport
            .prepare_snapshot_transition(PendingSnapshotTransition::new(
                id,
                PendingSnapshotTransitionPayload::CampaignExit {
                    exit_code,
                    engine: None,
                },
                bytes.len() as u64,
            ));
        client
            .incoming
            .send(NetEvent::PrepareSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::CampaignExit {
                    exit_code,
                    engine_bytes: bytes.clone(),
                },
            })
            .unwrap();
        client.drain();
        assert!(
            matches!(client.outgoing.try_recv().unwrap(), NetOutbound::SnapshotTransitionReady { id: ready } if ready == id)
        );
        client
            .incoming
            .send(NetEvent::CommitSnapshotTransition { id })
            .unwrap();
        client.drain();
        let transition = client
            .host
            .transport
            .take_committed_snapshot_transition()
            .unwrap();
        match transition.into_payload() {
            PendingSnapshotTransitionPayload::CampaignExit {
                exit_code: actual,
                engine: Some(engine),
            } => {
                assert_eq!(actual, exit_code);
                assert_eq!(engine.encode_native_snapshot(), bytes);
            }
            _ => panic!("unexpected committed mission completion"),
        }
        // Consuming a commit retires the old transport; it must not resume
        // gameplay or hand out the committed payload a second time.
        assert!(
            client
                .host
                .transport
                .take_committed_snapshot_transition()
                .is_none()
        );
        assert!(client.host.transport.reconnecting());
    }
}

/// The restart deadlock (#43): the host commits a transition and immediately
/// rebuilds its mission transport, so a peer that acknowledged the prepare can
/// lose the commit frame with the generation that prepared it. The replacement
/// mission's `BeginSim` must then be accepted: a prepared transition belongs to
/// the transport generation that prepared it, never to the next one.
#[test]
fn a_lost_commit_cannot_suppress_the_replacement_missions_begin_sim() {
    use crate::game_session::runtime::MultiplayerAdmission;
    use crate::host::{PendingSnapshotTransition, PendingSnapshotTransitionPayload};
    use robin_engine::game_operation::GameCode;
    use robin_engine::multiplayer::SnapshotTransitionPayload;

    let mut host = Peer::new(PlayerId::HOST);
    let mut client = Peer::new(PlayerId(1));
    let failed_engine = host.manager.engine.encode_native_snapshot();
    let id = host
        .net()
        .begin_campaign_exit_transition(GameCode::LevelFailed, failed_engine.clone())
        .unwrap();
    host.host
        .transport
        .prepare_snapshot_transition(PendingSnapshotTransition::new(
            id,
            PendingSnapshotTransitionPayload::CampaignExit {
                exit_code: GameCode::LevelFailed,
                engine: None,
            },
            failed_engine.len() as u64,
        ));
    client
        .incoming
        .send(NetEvent::PrepareSnapshotTransition {
            id,
            payload: SnapshotTransitionPayload::CampaignExit {
                exit_code: GameCode::LevelFailed,
                engine_bytes: failed_engine.clone(),
            },
        })
        .unwrap();
    client.drain();
    assert!(
        matches!(
            client.outgoing.try_recv().unwrap(),
            NetOutbound::SnapshotTransitionReady { id: ready } if ready == id
        ),
        "the peer must acknowledge the prepare before the generation ends"
    );
    assert!(client.host.transport.has_snapshot_transition());

    // The host committed and tore the old mission transport down; the commit
    // frame died with it.
    client.incoming.send(NetEvent::Disconnected).unwrap();
    assert!(client.drain(), "a lost generation holds simulation");
    client.incoming.send(NetEvent::Reconnected).unwrap();
    client.drain();

    let replacement = Peer::new_at(PlayerId::HOST, 0);
    client
        .incoming
        .send(NetEvent::InitialSnapshot {
            frame: 0,
            engine_bytes: replacement.manager.engine.encode_native_snapshot(),
            assets_digest: replacement.assets.assets_digest(None),
        })
        .unwrap();
    client.drain();
    assert_eq!(
        client.timeline.multiplayer().admission(),
        MultiplayerAdmission::PeerWaitingForBegin { snapshot_frame: 0 },
        "the adopted replacement snapshot waits for its own start barrier"
    );
    client
        .incoming
        .send(NetEvent::BeginSim {
            frame: 0,
            start_epoch_ms: 0,
        })
        .unwrap();
    client.drain();
    assert_eq!(
        client.timeline.multiplayer().admission(),
        MultiplayerAdmission::Running,
        "the replacement mission's BeginSim must release this peer"
    );
}

/// The #43 capture's second strand, at the story layer: the mission opens a
/// page at frame 0 of a restarted campaign mission while the peer's replacement
/// transport is admitted but still in `PeerWaitingForBegin`. The peer cannot
/// see a page in that state, so the page must complete on the host's own
/// decision instead of holding the mission for a seat that is not simulating.
///
/// The seat set is published by the host's transport
/// (`multiplayer/native/server.rs`), whose tests prove it withholds a seat
/// until the start barrier releases it; this harness substitutes socket
/// delivery, so it publishes the same fact here.
#[test]
fn a_page_never_awaits_a_seat_that_is_still_waiting_for_begin_sim() {
    use crate::game_session::runtime::MultiplayerAdmission;

    let mut host = Peer::new_at(PlayerId::HOST, 0);
    let mut client = Peer::new_at(PlayerId(1), 0);
    client
        .incoming
        .send(NetEvent::InitialSnapshot {
            frame: 0,
            engine_bytes: host.manager.engine.encode_native_snapshot(),
            assets_digest: host.assets.assets_digest(None),
        })
        .unwrap();
    client.drain();
    assert_eq!(
        client.timeline.multiplayer().admission(),
        MultiplayerAdmission::PeerWaitingForBegin { snapshot_frame: 0 },
        "the restart leaves the peer waiting for the replacement mission's start"
    );
    // The host's own admission hold runs until the start barrier releases; it
    // is a different wait (H20), and the page must not add one on top.
    assert!(host.drain());

    // The transport has not released seat 1 into the mission, so the published
    // mask is the host alone (its default) and the page owes the peer nothing.
    let kind = ModalKind::PopupText { text_id: 17 };
    host.emit(std::slice::from_ref(&kind));
    host.draw();
    let instance = host.visible.as_ref().expect("the page opened").0;
    let waiting = host.net().modal_waiting_names(instance, &kind);
    assert!(
        !waiting.iter().any(|name| name == "Laptop"),
        "a seat that cannot see the page must not be named as awaited: {waiting:?}"
    );
    host.click();
    assert_eq!(
        host.completed.len(),
        1,
        "the page completes on the host's decision instead of holding the mission"
    );
    assert!(!host.net().story_barrier_pending());
    assert!(
        host.net()
            .modal_wait_remaining_ms(instance, &kind, 0)
            .is_none(),
        "a page that awaits nobody has no countdown to run out"
    );
}

/// The other half of the same rule: a page drawn after the start barrier
/// released the seat still awaits it, so the mask can only narrow the barrier
/// to the seats that are really in the mission.
#[test]
fn a_page_awaits_a_seat_released_into_the_mission() {
    let (mut host, mut client, mut link) = pair();
    let kind = ModalKind::PopupText { text_id: 17 };
    host.emit(std::slice::from_ref(&kind));
    host.draw();
    let instance = host.visible.as_ref().expect("the page opened").0;
    host.click();
    assert!(
        host.gate.is_pending(),
        "a seat in the mission owes the page an answer"
    );
    assert_eq!(host.net().modal_waiting_names(instance, &kind), ["Laptop"]);
    for _ in 0..8 {
        link.pump(&mut host, &mut client, false);
        client.draw();
        if client
            .visible
            .as_ref()
            .is_some_and(|(opened, _)| *opened == instance)
            && !client.gate.is_pending()
        {
            client.click();
        }
        host.draw();
    }
    assert_eq!(
        host.completed.len(),
        1,
        "the released seat's acknowledgement completes the page"
    );
    assert!(!host.net().story_barrier_pending());
    assert!(!client.net().story_barrier_pending());
}

#[test]
#[ignore = "requires full game data via ROBINHOOD_DATA_DIR"]
fn one_robin_startup_scroll_reaches_both_players_in_authored_missions() {
    use robin_engine::engine::{
        Engine, EngineArgs, LevelLoadArgs, SimConfig, SimulationFrameInput,
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let data = robin_test_support::original_data::data_directory("");
    let (base_campaign, profiles, context) =
        crate::main_entry::rust_init_with_roots(Some(&data), Some(root)).unwrap();
    let files = context.preparation_files().unwrap().clone();
    let mut bank_host = Host::scratch(640.0, 480.0);
    bank_host
        .frontend
        .resources
        .frame_holder_before_publication_mut()
        .initialize_sprite_bank_with_files(".", &files)
        .unwrap();
    for mission_name in ["H01_Lin_VL", "S01_Not_VL"] {
        let mut campaign = base_campaign.clone();
        let mission = campaign
            .missions
            .iter()
            .position(|m| m.profile(&profiles).mission_filename == mission_name)
            .unwrap();
        campaign.force_next_mission(mission);
        let config = SimConfig {
            script_enabled: true,
            coop: robin_engine::coop::CoopRules {
                players: 2,
                team: [b'R', 0, 0, 0, 0],
                ..Default::default()
            },
            ..Default::default()
        };
        let (campaign, selected, seed, config) =
            Engine::select_next_mission(campaign, &profiles, 0, config);
        assert_eq!(selected, mission);
        let mut assets = LevelAssets::new();
        assets.profile_manager = profiles.clone();
        assets.sprite_scriptor = Arc::new(
            robin_engine::sprite_script::SpriteScriptor::with_resources(Arc::new(
                robin_engine::sprite_script::MissionResourceEnvironment::from_files(&files),
            )),
        );
        assets.bank_signature = bank_host.frontend.resources.frame_holder().signature();
        let path = files
            .resolve_data_path(&format!("Data/Levels/{mission_name}.scb"))
            .unwrap();
        let program = robin_engine::script_manager::ScriptProgram::from_scb(
            robin_assets::scb::parse_file(&path).unwrap(),
        )
        .unwrap();
        assets.scripts.mission_programs = Arc::new(std::collections::BTreeMap::from([(
            mission_name.to_owned(),
            Arc::new(program),
        )]));
        let mut text = robin_assets::resource_manager::ResourceManager::with_files(files.clone());
        text.attach_resource_file("Data/Text/Level.res").unwrap();
        (assets.peasant_firstnames, assets.peasant_surnames) =
            crate::game_session::load_peasant_name_pool(&mut text).unwrap();
        assets.fixed_vip_names = crate::game_session::load_fixed_vip_name_map(&mut text).unwrap();
        let loaded = robin_engine::engine::level_loading::load_mission_for_campaign_with_files(
            &campaign,
            &profiles,
            "Data/Levels",
            &mut |_| {},
            &files,
        )
        .unwrap();
        let engine = Engine::new(EngineArgs {
            campaign,
            level: LevelLoadArgs {
                assets: &mut assets,
                level_directory: "Data/Levels",
                progress: &mut |_| {},
                loaded,
                bg_pixel_dims: (4096.0, 4096.0),
            },
            ground_mark_sprite: None,
            titbit_row_frame_counts: Vec::new(),
            rng_seed: seed,
            original_rng_replay: None,
            sim_config: config,
        })
        .unwrap();
        assert_eq!(
            engine
                .pc_ids()
                .iter()
                .filter(|&&id| engine
                    .get_entity(id)
                    .and_then(robin_engine::element::Entity::pc_data)
                    .is_some_and(|pc| pc.playable
                        && pc.mission_role
                            == robin_engine::human_control::MissionRole::PlayerParty))
                .count(),
            1,
            "{mission_name}: fixture must exercise a one-character start"
        );
        let assets = Arc::new(assets);
        let mut host = Peer::new_at(PlayerId::HOST, 0);
        let mut client = Peer::new_at(PlayerId(1), 0);
        for peer in [&mut host, &mut client] {
            peer.assets = assets.clone();
            peer.manager = EngineManager::new(engine.clone());
        }
        client
            .incoming
            .send(NetEvent::InitialSnapshot {
                frame: 0,
                engine_bytes: host.manager.engine.encode_native_snapshot(),
                assets_digest: assets.assets_digest(
                    host.manager
                        .engine
                        .spellforge_package()
                        .map(|package| package.sha256),
                ),
            })
            .unwrap();
        let mut link = Link::default();
        for _ in 0..4 {
            link.pump(&mut host, &mut client, false);
        }
        for frame in 0..250 {
            for peer in [&mut host, &mut client] {
                peer.timeline.adopt_frame(TimelineFrame::from_wire(frame));
                peer.net().publish_frame(frame);
                let output = peer
                    .manager
                    .engine
                    .advance_frame_without_hash(
                        &assets,
                        SimulationFrameInput::default().with_post_initialize(frame == 0),
                    )
                    .unwrap();
                peer.host.apply_side_effects(output.events);
                peer.host.apply_side_effects(output.post_boundary_events);
                if let Some(events) = output.post_initialize_events {
                    peer.host.apply_side_effects(events);
                }
            }
            if !host.host.effects.pending_modal_kinds().is_empty() {
                break;
            }
        }
        assert_eq!(
            client.host.effects.popup_text_count(),
            0,
            "predicted client stories must wait for host authority"
        );
        assert!(
            host.host.effects.popup_text_count() > 0,
            "{mission_name}: actual mission startup must emit a scroll; pending {:?}",
            host.host.effects.pending_modal_kinds()
        );
        let modal_frame = host.timeline.frame_number();
        eprintln!("{mission_name}: startup scroll at frame {modal_frame}");
        for _ in 0..64 {
            link.pump(&mut host, &mut client, false);
            host.draw();
            client.draw();
            if host.visible.is_some() && !host.gate.is_pending() {
                host.click();
            }
            if client.visible.is_some() && !client.gate.is_pending() {
                client.click();
            }
        }
        assert!(!host.opened.is_empty(), "{mission_name}");
        assert_eq!(
            host.opened, client.opened,
            "{mission_name}: client must receive every starting scroll"
        );
        assert_eq!(host.opened, host.completed);
        assert_eq!(client.opened, client.completed);
        assert!(!host.net().story_barrier_pending());
        assert!(!client.net().story_barrier_pending());
        assert!(
            !host.drain(),
            "{mission_name}: both acknowledgements release the host"
        );
        // This fixture advances engine ticks without wall-clock sleeps. The
        // client's ordinary pacing gate may still be ahead of real time, but
        // it must have a finite deadline and no unresolved story barrier.
        assert!(
            client
                .timeline
                .multiplayer()
                .timing()
                .deadline_ms(modal_frame)
                .is_some(),
            "{mission_name}: client has a clock for resuming after the scroll"
        );
        assert_eq!(host.timeline.frame_number(), modal_frame);
        assert_eq!(client.timeline.frame_number(), modal_frame);
    }
}

#[test]
#[ignore = "requires full game data via ROBINHOOD_DATA_DIR"]
fn stock_five_player_navigation_tick_cost() {
    use robin_engine::engine::{
        Engine, EngineArgs, LevelLoadArgs, SimConfig, SimulationFrameInput,
    };
    let thread_cpu_ms = || {
        #[cfg(target_os = "linux")]
        {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // The benchmark owns this thread; measure its CPU consumption
            // separately from elapsed time spent descheduled or waiting.
            let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
            assert_eq!(result, 0, "cannot read benchmark thread CPU clock");
            Some(time.tv_sec as f64 * 1000. + time.tv_nsec as f64 / 1_000_000.)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None::<f64>
        }
    };
    let root = std::env::var_os("ROBIN_BENCH_INSTALL_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_path_buf()
        });
    let data = robin_test_support::original_data::data_directory("");
    let (base_campaign, profiles, context) =
        crate::main_entry::rust_init_with_roots(Some(&data), Some(&root)).unwrap();
    let files = context.preparation_files().unwrap().clone();
    let mut bank_host = Host::scratch(640.0, 480.0);
    bank_host
        .frontend
        .resources
        .frame_holder_before_publication_mut()
        .initialize_sprite_bank_with_files(".", &files)
        .unwrap();
    for mission_name in ["H07_Not_MK", "H01_Lin_VL", "S01_Not_VL"] {
        let mut campaign = base_campaign.clone();
        let mission = campaign
            .missions
            .iter()
            .position(|m| m.profile(&profiles).mission_filename == mission_name)
            .unwrap();
        campaign.force_next_mission(mission);
        let config = SimConfig {
            script_enabled: true,
            coop: robin_engine::coop::CoopRules {
                players: 5,
                team: [b'R', b'J', b'W', b'T', b'S'],
                ..Default::default()
            },
            ..Default::default()
        };
        let (campaign, selected, seed, config) =
            Engine::select_next_mission(campaign, &profiles, 0, config);
        assert_eq!(selected, mission);
        let mut assets = LevelAssets::new();
        assets.profile_manager = profiles.clone();
        assets.sprite_scriptor = Arc::new(
            robin_engine::sprite_script::SpriteScriptor::with_resources(Arc::new(
                robin_engine::sprite_script::MissionResourceEnvironment::from_files(&files),
            )),
        );
        assets.bank_signature = bank_host.frontend.resources.frame_holder().signature();
        let path = files
            .resolve_data_path(&format!("Data/Levels/{mission_name}.scb"))
            .unwrap();
        let program = robin_engine::script_manager::ScriptProgram::from_scb(
            robin_assets::scb::parse_file(&path).unwrap(),
        )
        .unwrap();
        assets.scripts.mission_programs = Arc::new(std::collections::BTreeMap::from([(
            mission_name.to_owned(),
            Arc::new(program),
        )]));
        let mut text = robin_assets::resource_manager::ResourceManager::with_files(files.clone());
        text.attach_resource_file("Data/Text/Level.res").unwrap();
        (assets.peasant_firstnames, assets.peasant_surnames) =
            crate::game_session::load_peasant_name_pool(&mut text).unwrap();
        assets.fixed_vip_names = crate::game_session::load_fixed_vip_name_map(&mut text).unwrap();
        let loaded = robin_engine::engine::level_loading::load_mission_for_campaign_with_files(
            &campaign,
            &profiles,
            "Data/Levels",
            &mut |_| {},
            &files,
        )
        .unwrap();
        let mut engine = Engine::new(EngineArgs {
            campaign,
            level: LevelLoadArgs {
                assets: &mut assets,
                level_directory: "Data/Levels",
                progress: &mut |_| {},
                loaded,
                bg_pixel_dims: (4096.0, 4096.0),
            },
            ground_mark_sprite: None,
            titbit_row_frame_counts: Vec::new(),
            rng_seed: seed,
            original_rng_replay: None,
            sim_config: config,
        })
        .unwrap();
        // Five seat-assigned PCs are the animated workload. `pc_ids()` also
        // contains the mission-authored PCs (nine total on H07: the five
        // co-op assignments plus four authored PCs), which still tick inside
        // `engine_tick`, so asserting `pc_ids().len() == 5` would fail before
        // any frame is measured. Fail loud unless all five seats have a
        // distinct assigned PC present in `pc_ids()`.
        let seat_pcs: Vec<robin_engine::element::EntityId> = (0..5)
            .map(|seat| {
                let assigned = engine
                    .seats()
                    .get(seat)
                    .and_then(|seat_state| seat_state.assigned_character)
                    .unwrap_or_else(|| {
                        panic!("{mission_name}: seat {seat} has no assigned character")
                    });
                assert!(
                    engine.pc_ids().contains(&assigned),
                    "{mission_name}: seat {seat} assigned PC {assigned:?} missing from pc_ids {:?}",
                    engine.pc_ids()
                );
                assigned
            })
            .collect();
        assert_eq!(
            seat_pcs.len(),
            5,
            "{mission_name}: five-player benchmark requires five seat PCs, got {seat_pcs:?} (pc_ids {:?})",
            engine.pc_ids()
        );
        for (index, pc_id) in seat_pcs.iter().enumerate() {
            assert!(
                !seat_pcs[..index].contains(pc_id),
                "{mission_name}: duplicate seat PC {pc_id:?} in {seat_pcs:?}"
            );
        }
        assert!(
            !assets.navigation.pathfinder_graph.nodes.is_empty(),
            "stock mission must retain its prepared navigation"
        );
        // Dense-checkpoint measurement (P0-2): besides the engine tick, time
        // the per-frame multiplayer checkpoint pipeline around it —
        // `SimSnapshot::new` (full `Engine` clone before the tick, mirroring
        // `RewindBuffer::begin_frame`'s pending dense capture), the post-tick
        // `state_hash`, and `encode_native_snapshot` on the just-cloned
        // checkpoint. Encode is not a per-frame live cost in production (it
        // runs on snapshot adoption and sparse-tier capture); it is timed
        // here because its length is the retained-size proxy and its cost is
        // what a compressed dense tier would pay every frame. All three are
        // read-only on the engine, so the simulated trajectory (and the tick
        // timings' workload) is identical to a tick-only run; the tick is
        // now timed inside this pipeline, so cache/allocator state from the
        // preceding clone can differ from the old tick-only loop.
        let mut timings = Vec::new();
        let mut cpu_timings = Vec::new();
        let mut clone_timings = Vec::new();
        let mut clone_cpu_timings = Vec::new();
        let mut encode_timings = Vec::new();
        let mut encode_cpu_timings = Vec::new();
        let mut hash_timings = Vec::new();
        let mut hash_cpu_timings = Vec::new();
        let mut encoded_lens: Vec<usize> = Vec::new();
        // Sparse-tier proxy, sampled every 100 frames: capture cost and
        // stored (zstd) bytes if this checkpoint were compressed.
        let mut compressed_timings = Vec::new();
        let mut compressed_lens: Vec<usize> = Vec::new();
        // Live dense window, mirroring `RetentionPolicy::Latest { capacity:
        // RECENT_TIMELINE_HISTORY_FRAMES }`: push the pre-tick clone, drop
        // the oldest once past capacity (the drop itself is untimed
        // bookkeeping between frames).
        let mut retained: VecDeque<robin_engine::sim_timeline::SimSnapshot> = VecDeque::new();
        let mut hash_checksum: u64 = 0;
        // Entity-table growth: exact occupied count, plus a lower bound on
        // `Entities::len()` (slots are append-only; removal tombstones a
        // slot in place, so max occupied index + 1 <= len, with equality
        // only when the last slot is occupied). `Entities::len` itself is
        // not exposed through the read-only `Engine` facade.
        let slot_stats = |engine: &Engine| -> (usize, usize) {
            let occupied = engine.entity_count();
            let slots_lower_bound = engine
                .entities_with_ids_iter()
                .map(|(id, _)| id.index() as usize + 1)
                .max()
                .unwrap_or(0);
            (occupied, slots_lower_bound)
        };
        let rss_kb = || -> Option<u64> {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("VmRSS:")?;
                rest.split_whitespace().next()?.parse::<u64>().ok()
            })
        };
        let (occupied_start, slots_lb_start) = slot_stats(&engine);
        let rss_before_kb = rss_kb();
        for frame in 0..2500 {
            // Animated workload: every 25 frames, each seat orders its own
            // PC to a point offset in x from that PC's current sim position.
            // The sign alternates per 25-frame block, so the destination is a
            // deterministic function of the frame index and sim state.
            // Positions are gathered before the timed advance call; the tick,
            // the dense clone, the post-tick hash and the checkpoint encode
            // are each timed separately below (presentation stays excluded).
            let player_inputs = if frame % 25 == 0 {
                let sign = if (frame / 25) % 2 == 0 { 48.0 } else { -48.0 };
                seat_pcs
                    .iter()
                    .enumerate()
                    .map(|(seat, &pc_id)| {
                        let position = engine
                            .get_entity(pc_id)
                            .unwrap_or_else(|| {
                                panic!("{mission_name}: PC {pc_id:?} missing at frame {frame}")
                            })
                            .element_data()
                            .position_map();
                        robin_engine::player_command::PlayerInput::new(
                            robin_engine::player_command::PlayerId(seat as u8),
                            robin_engine::player_command::PlayerCommand::GroupMove {
                                actors: vec![pc_id],
                                destination: robin_engine::coordinates::MapPoint::new(
                                    position.x + sign,
                                    position.y,
                                ),
                                running: false,
                                show_marker: false,
                                goal_override: None,
                                goal_sector_index_override: None,
                                door_route_override: None,
                                recorded_gate_routes: Vec::new(),
                                recorded_failed_gate_routes: Vec::new(),
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let frame_input = if player_inputs.is_empty() {
                SimulationFrameInput::default()
            } else {
                SimulationFrameInput::from_player_inputs(player_inputs)
            }
            .with_post_initialize(frame == 0);
            // Dense pre-tick checkpoint, mirroring `RewindBuffer::begin_frame`.
            let clone_cpu_started = thread_cpu_ms();
            let clone_started = std::time::Instant::now();
            let snapshot = robin_engine::sim_timeline::SimSnapshot::new(frame, &engine);
            let clone_elapsed = clone_started.elapsed().as_secs_f64() * 1000.;
            let clone_cpu_elapsed = clone_cpu_started
                .zip(thread_cpu_ms())
                .map(|(start, end)| end - start);
            let cpu_started = thread_cpu_ms();
            let started = std::time::Instant::now();
            engine
                .advance_frame_without_hash(&assets, frame_input)
                .unwrap();
            let elapsed = started.elapsed().as_secs_f64() * 1000.;
            let cpu_elapsed = cpu_started
                .zip(thread_cpu_ms())
                .map(|(start, end)| end - start);
            // Post-tick state hash (`advance_frame` computes this internally;
            // the tick above uses the hash-free variant so the two costs stay
            // separately attributable).
            let hash_cpu_started = thread_cpu_ms();
            let hash_started = std::time::Instant::now();
            let hash = robin_engine::replay::state_hash(&engine);
            let hash_elapsed = hash_started.elapsed().as_secs_f64() * 1000.;
            let hash_cpu_elapsed = hash_cpu_started
                .zip(thread_cpu_ms())
                .map(|(start, end)| end - start);
            hash_checksum ^= std::hint::black_box(hash);
            // Encode the retained pre-tick checkpoint. Its byte length is
            // the size proxy for one live dense snapshot; the retained
            // estimate reported below is 50x the mean encoded length.
            let encode_cpu_started = thread_cpu_ms();
            let encode_started = std::time::Instant::now();
            let encoded = snapshot.engine.encode_native_snapshot();
            let encode_elapsed = encode_started.elapsed().as_secs_f64() * 1000.;
            let encode_cpu_elapsed = encode_cpu_started
                .zip(thread_cpu_ms())
                .map(|(start, end)| end - start);
            let encoded_len = std::hint::black_box(encoded.len());
            drop(encoded);
            // Sparse-tier proxy on sampled frames only.
            let mut compressed_sample: Option<(f64, usize)> = None;
            if frame % 100 == 0 {
                let compressed_started = std::time::Instant::now();
                let compressed =
                    robin_engine::engine::CompressedEngineSnapshot::capture(&snapshot.engine)
                        .unwrap_or_else(|error| {
                            panic!("{mission_name}: compressed capture failed: {error}")
                        });
                let compressed_elapsed = compressed_started.elapsed().as_secs_f64() * 1000.;
                compressed_sample = Some((compressed_elapsed, compressed.stored_bytes()));
            }
            retained.push_back(snapshot);
            if retained.len() > robin_engine::sim_timeline::RECENT_TIMELINE_HISTORY_FRAMES {
                retained.pop_front();
            }
            if frame >= 25 {
                timings.push(elapsed);
                if let Some(cpu) = cpu_elapsed {
                    cpu_timings.push(cpu);
                }
                clone_timings.push(clone_elapsed);
                if let Some(cpu) = clone_cpu_elapsed {
                    clone_cpu_timings.push(cpu);
                }
                encode_timings.push(encode_elapsed);
                if let Some(cpu) = encode_cpu_elapsed {
                    encode_cpu_timings.push(cpu);
                }
                hash_timings.push(hash_elapsed);
                if let Some(cpu) = hash_cpu_elapsed {
                    hash_cpu_timings.push(cpu);
                }
                encoded_lens.push(encoded_len);
                if let Some((compressed_elapsed, stored_bytes)) = compressed_sample {
                    compressed_timings.push(compressed_elapsed);
                    compressed_lens.push(stored_bytes);
                }
            }
        }
        // Nearest-rank percentiles for both clocks.
        fn percentile(sorted: &[f64], pct: f64) -> Option<f64> {
            if sorted.is_empty() {
                return None;
            }
            let rank = (pct / 100.0 * sorted.len() as f64).ceil() as usize;
            let index = rank.saturating_sub(1).min(sorted.len().saturating_sub(1));
            Some(sorted[index])
        }
        timings.sort_by(f64::total_cmp);
        cpu_timings.sort_by(f64::total_cmp);
        let wall_p50_ms = percentile(&timings, 50.0).unwrap();
        let wall_p95_ms = percentile(&timings, 95.0).unwrap();
        let wall_p99_ms = percentile(&timings, 99.0).unwrap();
        let wall_p99_9_ms = percentile(&timings, 99.9).unwrap();
        let wall_max_ms = timings.last().copied().unwrap();
        let cpu_p50_ms = percentile(&cpu_timings, 50.0);
        let cpu_p95_ms = percentile(&cpu_timings, 95.0);
        let cpu_p99_ms = percentile(&cpu_timings, 99.0);
        let cpu_p99_9_ms = percentile(&cpu_timings, 99.9);
        let cpu_max_ms = cpu_timings.last().copied();
        // Dense-pipeline percentiles (wall clock, same nearest-rank rule).
        fn sorted_stats(sorted: &[f64]) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
            (
                percentile(sorted, 50.0),
                percentile(sorted, 95.0),
                percentile(sorted, 99.0),
                sorted.last().copied(),
            )
        }
        clone_timings.sort_by(f64::total_cmp);
        encode_timings.sort_by(f64::total_cmp);
        hash_timings.sort_by(f64::total_cmp);
        compressed_timings.sort_by(f64::total_cmp);
        let (clone_p50_ms, clone_p95_ms, clone_p99_ms, clone_max_ms) = sorted_stats(&clone_timings);
        let (encode_p50_ms, encode_p95_ms, encode_p99_ms, encode_max_ms) =
            sorted_stats(&encode_timings);
        let (hash_p50_ms, hash_p95_ms, hash_p99_ms, hash_max_ms) = sorted_stats(&hash_timings);
        let (compressed_p50_ms, compressed_p95_ms, compressed_p99_ms, compressed_max_ms) =
            sorted_stats(&compressed_timings);
        clone_cpu_timings.sort_by(f64::total_cmp);
        encode_cpu_timings.sort_by(f64::total_cmp);
        hash_cpu_timings.sort_by(f64::total_cmp);
        let (clone_cpu_p50_ms, clone_cpu_p95_ms, clone_cpu_p99_ms, clone_cpu_max_ms) =
            sorted_stats(&clone_cpu_timings);
        let (encode_cpu_p50_ms, encode_cpu_p95_ms, encode_cpu_p99_ms, encode_cpu_max_ms) =
            sorted_stats(&encode_cpu_timings);
        let (hash_cpu_p50_ms, hash_cpu_p95_ms, hash_cpu_p99_ms, hash_cpu_max_ms) =
            sorted_stats(&hash_cpu_timings);
        encoded_lens.sort_unstable();
        let encoded_mean_bytes = if encoded_lens.is_empty() {
            None
        } else {
            Some(encoded_lens.iter().sum::<usize>() as f64 / encoded_lens.len() as f64)
        };
        let encoded_p50_bytes = encoded_lens
            .get(encoded_lens.len() / 2)
            .copied()
            .or_else(|| encoded_lens.first().copied());
        let encoded_max_bytes = encoded_lens.last().copied();
        compressed_lens.sort_unstable();
        let compressed_mean_bytes = if compressed_lens.is_empty() {
            None
        } else {
            Some(compressed_lens.iter().sum::<usize>() as f64 / compressed_lens.len() as f64)
        };
        let dense_window = robin_engine::sim_timeline::RECENT_TIMELINE_HISTORY_FRAMES as f64;
        let (occupied_end, slots_lb_end) = slot_stats(&engine);
        let rss_after_loop_kb = rss_kb();
        let retained_len_at_end = retained.len();
        // Shallow inline size only (Vec/Arc headers inside the snapshot);
        // NOT a heap estimate -- the encoded length above is the size proxy.
        let shallow_snapshot_bytes = retained
            .front()
            .map(|snapshot| std::mem::size_of_val(snapshot))
            .unwrap_or(0);
        drop(retained);
        let rss_after_retained_drop_kb = rss_kb();
        let pass = wall_p99_ms <= 20.0 && wall_p99_9_ms <= 20.0;
        println!(
            "ROBIN_TICK_BENCH_JSON:{}",
            serde_json::json!({
                "mission": mission_name,
                "players": 5,
                "frames_total": 2500,
                "frames_timed": timings.len(),
                "warmup_excluded": 25,
                "wall_p50_ms": wall_p50_ms,
                "wall_p95_ms": wall_p95_ms,
                "wall_p99_ms": wall_p99_ms,
                "wall_p99_9_ms": wall_p99_9_ms,
                "wall_max_ms": wall_max_ms,
                "cpu_p50_ms": cpu_p50_ms,
                "cpu_p95_ms": cpu_p95_ms,
                "cpu_p99_ms": cpu_p99_ms,
                "cpu_p99_9_ms": cpu_p99_9_ms,
                "cpu_max_ms": cpu_max_ms,
                "dense_window_frames": robin_engine::sim_timeline::RECENT_TIMELINE_HISTORY_FRAMES,
                "retained_len_at_end": retained_len_at_end,
                "clone_wall_p50_ms": clone_p50_ms,
                "clone_wall_p95_ms": clone_p95_ms,
                "clone_wall_p99_ms": clone_p99_ms,
                "clone_wall_max_ms": clone_max_ms,
                "clone_cpu_p50_ms": clone_cpu_p50_ms,
                "clone_cpu_p95_ms": clone_cpu_p95_ms,
                "clone_cpu_p99_ms": clone_cpu_p99_ms,
                "clone_cpu_max_ms": clone_cpu_max_ms,
                "encode_wall_p50_ms": encode_p50_ms,
                "encode_wall_p95_ms": encode_p95_ms,
                "encode_wall_p99_ms": encode_p99_ms,
                "encode_wall_max_ms": encode_max_ms,
                "encode_cpu_p50_ms": encode_cpu_p50_ms,
                "encode_cpu_p95_ms": encode_cpu_p95_ms,
                "encode_cpu_p99_ms": encode_cpu_p99_ms,
                "encode_cpu_max_ms": encode_cpu_max_ms,
                "hash_wall_p50_ms": hash_p50_ms,
                "hash_wall_p95_ms": hash_p95_ms,
                "hash_wall_p99_ms": hash_p99_ms,
                "hash_wall_max_ms": hash_max_ms,
                "hash_cpu_p50_ms": hash_cpu_p50_ms,
                "hash_cpu_p95_ms": hash_cpu_p95_ms,
                "hash_cpu_p99_ms": hash_cpu_p99_ms,
                "hash_cpu_max_ms": hash_cpu_max_ms,
                "hash_checksum": hash_checksum,
                "compressed_capture_samples": compressed_timings.len(),
                "compressed_wall_p50_ms": compressed_p50_ms,
                "compressed_wall_p95_ms": compressed_p95_ms,
                "compressed_wall_p99_ms": compressed_p99_ms,
                "compressed_wall_max_ms": compressed_max_ms,
                "encoded_bytes_mean": encoded_mean_bytes,
                "encoded_bytes_p50": encoded_p50_bytes,
                "encoded_bytes_max": encoded_max_bytes,
                "retained_encoded_estimate_mean_bytes": encoded_mean_bytes.map(|mean| mean * dense_window),
                "retained_encoded_estimate_p50_bytes": encoded_p50_bytes.map(|p50| p50 as f64 * dense_window),
                "compressed_stored_bytes_mean": compressed_mean_bytes,
                "retained_compressed_estimate_mean_bytes": compressed_mean_bytes.map(|mean| mean * dense_window),
                "shallow_snapshot_bytes": shallow_snapshot_bytes,
                "slots_occupied_start": occupied_start,
                "slots_occupied_end": occupied_end,
                "slots_len_lower_bound_start": slots_lb_start,
                "slots_len_lower_bound_end": slots_lb_end,
                "rss_before_kb": rss_before_kb,
                "rss_after_loop_kb": rss_after_loop_kb,
                "rss_after_retained_drop_kb": rss_after_retained_drop_kb,
                "budget_ms": 20.0,
                "pass": pass,
            })
        );
        assert!(
            wall_p99_ms <= 20.0 && wall_p99_9_ms <= 20.0,
            "{mission_name}: wall p99={wall_p99_ms:.3} ms p99.9={wall_p99_9_ms:.3} ms exceeds 20.0 ms budget"
        );
    }
}

// ── Tier-0 soak driver ────────────────────────────────────────────
//
// A scripted two-peer session on the synthetic scriptless level (two real
// PCs added to the host engine before the snapshot the client adopts).
// Commands are a pure function of frame number; faults are a pure function
// of the seed. Wall-clock pacing is the only substituted piece: frames step
// when the harness says so, while admission/clock pauses still gate the
// *modal* and *reconnect* phases exactly as production gates simulation.

/// Soak sessions start at frame 0 so both peers' rewind journals seed from
/// the frame-0 checkpoint (see `soak_pair`).
const SOAK_START_FRAME: u32 = 0;

fn soak_fault_config(seed: u64) -> FaultConfig {
    if seed == 0 {
        return FaultConfig::ZERO;
    }
    let mut rng =
        fastrand::Rng::with_seed(0x534F_414B_434F_4E46 ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let pick = |rng: &mut fastrand::Rng, values: &[f64]| values[rng.usize(0..values.len())];
    FaultConfig {
        control_delay_max_pumps: rng.u32(0..=5),
        gameplay_delay_max_pumps: rng.u32(2..=8),
        gameplay_drop_pct: pick(&mut rng, &[0.0, 0.02, 0.05]),
        gameplay_dup_pct: pick(&mut rng, &[0.0, 0.02, 0.05]),
        advisory_drop_pct: pick(&mut rng, &[0.0, 0.1, 0.25]),
        modal_dup_pct: 0.25,
    }
}

/// Pair two engines that both carry one real PC (host seat's and client
/// seat's), using the legacy link for the snapshot/BeginSim handshake, then
/// hand over to faulted delivery. Returns each seat's PC id.
fn soak_pair() -> (
    Peer,
    Peer,
    Link,
    robin_engine::element::EntityId,
    robin_engine::element::EntityId,
) {
    use robin_engine::element::Posture;
    // Soak sessions start at frame 0, not RESTORED_FRAME: the timeline
    // journal only records frames once a checkpoint exists, and the first
    // sparse checkpoint lands at frame 0 (every 250 thereafter). Starting
    // at 133 would leave the host journal empty until frame 250, so every
    // host late-input splice would fail into a resync — a fixture artifact,
    // not production behavior (production hosts journal from mission
    // frame 0). The client journal is seeded by snapshot adoption either
    // way.
    let mut host = Peer::new_at(PlayerId::HOST, SOAK_START_FRAME);
    let mut client = Peer::new_at(PlayerId(1), SOAK_START_FRAME);
    let host_pc = crate::host::test_support::add_pc_with_status(
        &mut host.manager.engine,
        100.0,
        100.0,
        Posture::Upright,
        true,
        100,
    );
    let client_pc = crate::host::test_support::add_pc_with_status(
        &mut host.manager.engine,
        200.0,
        100.0,
        Posture::Upright,
        true,
        100,
    );
    // The synthetic PCs carry profile_index 0; give both peers' assets the
    // matching character profile so engine titbit sync can resolve them.
    for peer in [&mut host, &mut client] {
        let assets = Arc::make_mut(&mut peer.assets);
        Arc::make_mut(&mut assets.profile_manager)
            .characters
            .push(Default::default());
    }
    let mut link = Link::default();
    client
        .incoming
        .send(NetEvent::InitialSnapshot {
            frame: SOAK_START_FRAME,
            engine_bytes: host.manager.engine.encode_native_snapshot(),
            assets_digest: client.assets.assets_digest(None),
        })
        .unwrap();
    for _ in 0..20 {
        assert!(host.drain());
        assert_eq!(host.timeline.frame_number(), SOAK_START_FRAME);
        assert_eq!(client.timeline.frame_number(), 0);
    }
    for _ in 0..4 {
        link.pump(&mut host, &mut client, false);
    }
    assert!(!host.drain());
    assert_eq!(client.timeline.frame_number(), SOAK_START_FRAME);
    assert_eq!(
        robin_engine::replay::state_hash(&host.manager.engine),
        robin_engine::replay::state_hash(&client.manager.engine)
    );
    host.publish_simulation_seats(0b11);
    (host, client, link, host_pc, client_pc)
}

/// The scripted command rotation: a pure function of frame number (issue
/// cadence 10 frames, alternating seats offset by 5), covering selection,
/// stopping, posture, quick groups and the alt-lock toggle the live input
/// path emits. A live-driver `GroupMove` is intentionally absent: the
/// synthetic scriptless level has no sector topology, and movement
/// construction panics by fixture invariant (`group_move_source_sector` in
/// `engine/movement.rs`) on any PC placed here — identically on both peers,
/// so it can neither run nor diverge in Tier-0. Move-order construction is
/// covered by the authored-level bench/live drivers instead.
fn soak_command(
    _peer_engine: &robin_engine::engine::Engine,
    pc: robin_engine::element::EntityId,
    issue_frame: u32,
) -> PlayerCommand {
    match (issue_frame / 10) % 7 {
        0 => PlayerCommand::SelectPc {
            pc_id: pc,
            append: false,
        },
        1 => PlayerCommand::StopPc { pc_id: pc },
        2 => PlayerCommand::CrouchDown,
        3 => PlayerCommand::StandUp,
        4 => PlayerCommand::AssignQuickGroup {
            index: ((issue_frame / 10) % 4) as u8,
        },
        5 => PlayerCommand::RecallQuickGroup {
            index: ((issue_frame / 10) % 4) as u8,
        },
        _ => PlayerCommand::SetLockAlt((issue_frame / 70) % 2 == 0),
    }
}

#[derive(Default, Debug)]
struct SoakReport {
    frames_run: u32,
    recoveries: u32,
    injected_disconnects: u32,
    dropped_gameplay: u64,
    duplicated_gameplay: u64,
    dropped_advisory: u64,
    delivered: u64,
}

/// One faulted pump cycle without stepping: capture, deliver due, drain both
/// peers and accumulate due inputs into the held staging (the live driver's
/// frame staging does the same across drains within one frame).
fn soak_pump(
    host: &mut Peer,
    client: &mut Peer,
    link: &mut Link,
    held_host: &mut Vec<PlayerInput>,
    held_client: &mut Vec<PlayerInput>,
    seed: u64,
    phase: &str,
) {
    link.capture_faulted(host, client);
    link.deliver_due(host, client);
    let trace = std::env::var_os("SOAK_TRACE").is_some();
    match host.drain_soak() {
        Ok((inputs, rewrote, rollback, admissions)) => {
            if trace && (rewrote || rollback || !admissions.is_empty()) {
                eprintln!(
                    "soak seed {seed} HOST REWRITE frame={} rewrote={rewrote} rollback={rollback} admissions={admissions:?} inputs={inputs:?}",
                    host.timeline.frame_number()
                );
            }
            held_host.extend(inputs);
        }
        Err(error) => panic!("soak seed {seed} {phase}: host drain failed (Fatal class): {error}"),
    }
    match client.drain_soak() {
        Ok((inputs, rewrote, rollback, admissions)) => {
            if trace && (rewrote || rollback || !admissions.is_empty()) {
                eprintln!(
                    "soak seed {seed} CLIENT REWRITE frame={} rewrote={rewrote} rollback={rollback} admissions={admissions:?} inputs={inputs:?}",
                    client.timeline.frame_number()
                );
            }
            held_client.extend(inputs);
        }
        Err(error) => {
            panic!("soak seed {seed} {phase}: client drain failed (Fatal class): {error}")
        }
    }
}

/// Pump (without stepping) until both scheduled queues flush. Bounded; the
/// delivery horizon is max-delay pumps, so exceeding it means wedged faults.
fn soak_settle(
    host: &mut Peer,
    client: &mut Peer,
    link: &mut Link,
    held_host: &mut Vec<PlayerInput>,
    held_client: &mut Vec<PlayerInput>,
    seed: u64,
) {
    for _ in 0..64 {
        soak_pump(host, client, link, held_host, held_client, seed, "settle");
        if link.fault_queues_empty() {
            return;
        }
    }
    panic!("soak seed {seed}: scheduled queues never settled");
}

fn soak_hashes_equal(host: &Peer, client: &Peer) -> bool {
    robin_engine::replay::state_hash(&host.manager.engine)
        == robin_engine::replay::state_hash(&client.manager.engine)
}

/// Modeled disconnect/reconnect through the production path: in-flight
/// traffic dies with the connection, the client takes Disconnected, adopts a
/// fresh host snapshot at the host's current frame, republishes ReadyToSim,
/// and the synthesized BeginSim releases it. Recovery is asserted bounded
/// (64 pumps), seats unchanged, and per-seat selection equal to the host's
/// authoritative selection at the drop.
fn soak_reconnect(
    host: &mut Peer,
    client: &mut Peer,
    link: &mut Link,
    held_host: &mut Vec<PlayerInput>,
    held_client: &mut Vec<PlayerInput>,
    seed: u64,
) {
    if std::env::var_os("SOAK_TRACE").is_some() {
        eprintln!(
            "soak seed {seed} RECONNECT at frame {}",
            host.timeline.frame_number()
        );
    }
    let host_selection: Vec<_> = host.manager.engine.hero_selection(PlayerId::HOST).to_vec();
    let client_selection: Vec<_> = host.manager.engine.hero_selection(PlayerId(1)).to_vec();
    link.capture_faulted(host, client);
    link.clear_scheduled();
    held_host.clear();
    held_client.clear();
    // The resync generation abandons every predicted future input on both
    // sides (production: the client's Disconnected clears its queue and the
    // host's resync abandons prediction likewise). Inputs already delivered
    // but not yet due are lost with the old connection, symmetrically.
    host.timeline.network_mut().discard_pending_inputs();
    client.incoming.send(NetEvent::Disconnected).unwrap();
    let _ = client.drain_soak().expect("disconnect drain must succeed");
    client.incoming.send(NetEvent::Reconnected).unwrap();
    let _ = client.drain_soak().expect("reconnect drain must succeed");
    let frame = host.timeline.frame_number();
    client
        .incoming
        .send(NetEvent::InitialSnapshot {
            frame,
            engine_bytes: host.manager.engine.encode_native_snapshot(),
            assets_digest: client.assets.assets_digest(None),
        })
        .unwrap();
    let _ = client.drain_soak().expect("snapshot adoption must succeed");
    // Production recovery retransmits retained modal progress/decisions so a
    // lost ACK/decision survives the drop (legacy reconnect path does this).
    for message in link.recovery.messages() {
        let event = match message {
            NetMsg::ModalProgress(progress) => NetEvent::ModalProgress(progress),
            NetMsg::ModalDecision(decision) => NetEvent::ModalDecision(decision),
            other => panic!("unexpected recovery message {other:?}"),
        };
        link.schedule(true, true, event);
    }
    use crate::game_session::runtime::MultiplayerAdmission;
    let mut recovered = false;
    for _ in 0..64 {
        soak_pump(
            host,
            client,
            link,
            held_host,
            held_client,
            seed,
            "reconnect",
        );
        if client.timeline.multiplayer().admission() == MultiplayerAdmission::Running
            && client.timeline.frame_number() == host.timeline.frame_number()
        {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "soak seed {seed}: client did not recover within 64 pumps"
    );
    held_host.clear();
    held_client.clear();
    assert_eq!(host.host.transport.local_seat(), PlayerId::HOST);
    assert_eq!(client.host.transport.local_seat(), PlayerId(1));
    assert_eq!(host.net().session_seats().mask(), 0b11);
    assert_eq!(
        host.manager.engine.hero_selection(PlayerId::HOST),
        host_selection.as_slice()
    );
    assert_eq!(
        client.manager.engine.hero_selection(PlayerId::HOST),
        host_selection.as_slice(),
        "soak seed {seed}: host-seat selection preserved across reconnect"
    );
    assert_eq!(
        client.manager.engine.hero_selection(PlayerId(1)),
        client_selection.as_slice(),
        "soak seed {seed}: client-seat selection preserved across reconnect"
    );
    assert!(
        soak_hashes_equal(host, client),
        "soak seed {seed}: hashes must agree immediately after snapshot recovery"
    );
}

/// Drive one host-emitted modal to completion under faults without stepping
/// either engine (production pauses simulation at the story barrier).
fn soak_modal_phase(
    host: &mut Peer,
    client: &mut Peer,
    link: &mut Link,
    held_host: &mut Vec<PlayerInput>,
    held_client: &mut Vec<PlayerInput>,
    seed: u64,
) {
    let kind = ModalKind::PopupText { text_id: 17 };
    let before = host.completed.len();
    host.emit(std::slice::from_ref(&kind));
    for _ in 0..400 {
        soak_pump(host, client, link, held_host, held_client, seed, "modal");
        host.draw();
        client.draw();
        if host.visible.is_some() && !host.gate.is_pending() {
            host.click();
        }
        if client.visible.is_some() && !client.gate.is_pending() {
            client.click();
        }
        if host.completed.len() > before && client.completed.len() > before {
            break;
        }
    }
    assert_eq!(
        host.completed.len(),
        before + 1,
        "soak seed {seed}: host modal stuck"
    );
    assert_eq!(
        client.completed.len(),
        before + 1,
        "soak seed {seed}: client modal stuck"
    );
    assert_eq!(
        host.opened, client.opened,
        "soak seed {seed}: modal occurrences diverge"
    );
    assert_eq!(host.opened, host.completed);
    assert_eq!(client.opened, client.completed);
}

fn run_soak(
    seed: u64,
    frames: u32,
    config: FaultConfig,
    inject_modal: bool,
    inject_disconnect: bool,
) -> SoakReport {
    use crate::game_session::runtime::MultiplayerAdmission;
    let (mut host, mut client, mut link, host_pc, client_pc) = soak_pair();
    link.enable_faults(config, seed);
    let mut report = SoakReport::default();
    let mut script_rng = fastrand::Rng::with_seed(seed ^ 0xBEEF_0000_0000_0001);
    let modal_frame = SOAK_START_FRAME + 150 + script_rng.u32(0..200);
    let disconnect_frame = SOAK_START_FRAME + 100 + script_rng.u32(0..200);
    let mut held_host: Vec<PlayerInput> = Vec::new();
    let mut held_client: Vec<PlayerInput> = Vec::new();
    let mut modal_done = !inject_modal;
    let mut disconnect_done = !inject_disconnect;
    // Last boundary at which hash equality was verified. Gameplay faults
    // recorded since the last reconnect explain a mismatch at `now` only
    // when their target lies in [verified_frame, now).
    let mut verified_frame = SOAK_START_FRAME;
    let mut trace_equal = true;
    let mut iterations = 0u32;
    while report.frames_run < frames {
        iterations += 1;
        assert!(
            iterations <= frames + 4096,
            "soak seed {seed}: exceeded iteration budget at {} frames",
            report.frames_run
        );
        let frame = host.timeline.frame_number();
        assert_eq!(
            client.timeline.frame_number(),
            frame,
            "soak seed {seed}: cursors drifted"
        );
        if !modal_done && frame >= modal_frame {
            soak_modal_phase(
                &mut host,
                &mut client,
                &mut link,
                &mut held_host,
                &mut held_client,
                seed,
            );
            modal_done = true;
        }
        if !disconnect_done && frame >= disconnect_frame {
            soak_reconnect(
                &mut host,
                &mut client,
                &mut link,
                &mut held_host,
                &mut held_client,
                seed,
            );
            report.injected_disconnects += 1;
            report.recoveries += 1;
            disconnect_done = true;
            link.faults_mut().reset_segment();
        }
        // Admission/story pause gate: pump without stepping (clock pacing is
        // substituted by stepping when unpaused; story/admission are not).
        if host.timeline.multiplayer().admission() != MultiplayerAdmission::Running
            || client.timeline.multiplayer().admission() != MultiplayerAdmission::Running
            || host.net().story_barrier_pending()
            || client.net().story_barrier_pending()
        {
            if iterations % 256 == 0 {
                eprintln!(
                    "soak seed {seed} paused iter={iterations} frame={frame} host_adm={:?} client_adm={:?} host_story={} client_story={} reconnect_req={} queues_empty={} visible={:?}/{:?}",
                    host.timeline.multiplayer().admission(),
                    client.timeline.multiplayer().admission(),
                    host.net().story_barrier_pending(),
                    client.net().story_barrier_pending(),
                    link.faults().reconnect_requested,
                    link.fault_queues_empty(),
                    host.visible,
                    client.visible,
                );
            }
            soak_pump(
                &mut host,
                &mut client,
                &mut link,
                &mut held_host,
                &mut held_client,
                seed,
                "paused",
            );
            if link.faults().reconnect_requested {
                link.faults_mut().reconnect_requested = false;
                soak_reconnect(
                    &mut host,
                    &mut client,
                    &mut link,
                    &mut held_host,
                    &mut held_client,
                    seed,
                );
                report.recoveries += 1;
                link.faults_mut().reset_segment();
                continue;
            }
            if host.visible.is_some() && !host.gate.is_pending() {
                host.click();
            }
            if client.visible.is_some() && !client.gate.is_pending() {
                client.click();
            }
            continue;
        }
        if frame % 10 == 0 {
            let command = soak_command(&host.manager.engine, host_pc, frame);
            host.issue_soak(command);
        }
        if frame % 10 == 5 {
            let command = soak_command(&client.manager.engine, client_pc, frame);
            client.issue_soak(command);
        }
        if frame % 25 == 0 {
            let hash = robin_engine::replay::state_hash(&host.manager.engine);
            host.net().send_state_hash(frame, hash, frame, 0).unwrap();
            let client_hash = robin_engine::replay::state_hash(&client.manager.engine);
            client
                .timeline
                .network_mut()
                .remember_local_hash(frame, client_hash);
        }
        soak_pump(
            &mut host,
            &mut client,
            &mut link,
            &mut held_host,
            &mut held_client,
            seed,
            "step",
        );
        if link.faults().reconnect_requested {
            link.faults_mut().reconnect_requested = false;
            soak_reconnect(
                &mut host,
                &mut client,
                &mut link,
                &mut held_host,
                &mut held_client,
                seed,
            );
            report.recoveries += 1;
            link.faults_mut().reset_segment();
            continue;
        }
        // A drain can move admission out of Running mid-iteration (host
        // resync from a below-horizon late input, story barrier). Production
        // pauses before the next tick; stepping here would strand the
        // resync: its BeginSim names the pre-step frame and a stepped
        // cursor makes that BeginSim stale. Pump through the paused branch
        // instead, with held inputs retained.
        if host.timeline.multiplayer().admission() != MultiplayerAdmission::Running
            || client.timeline.multiplayer().admission() != MultiplayerAdmission::Running
            || host.net().story_barrier_pending()
            || client.net().story_barrier_pending()
        {
            continue;
        }
        for held in [&mut held_host, &mut held_client] {
            held.sort_by_key(|input| input.player_id.0);
        }
        let host_inputs = std::mem::take(&mut held_host);
        let client_inputs = std::mem::take(&mut held_client);
        let trace = std::env::var_os("SOAK_TRACE").is_some();
        if trace {
            eprintln!(
                "soak seed {seed} step frame={frame} host_in={host_inputs:?} client_in={client_inputs:?}"
            );
        }
        host.step_soak(host_inputs);
        client.step_soak(client_inputs);
        if trace {
            let equal = soak_hashes_equal(&host, &client);
            if equal != trace_equal {
                trace_equal = equal;
                eprintln!(
                    "soak seed {seed} HASH {} after frame {frame}: host={:016x} client={:016x}",
                    if equal { "RECONVERGED" } else { "DIVERGED" },
                    robin_engine::replay::state_hash(&host.manager.engine),
                    robin_engine::replay::state_hash(&client.manager.engine)
                );
            }
        }
        report.frames_run += 1;
        let now = host.timeline.frame_number();
        if now % 25 == 0 {
            soak_settle(
                &mut host,
                &mut client,
                &mut link,
                &mut held_host,
                &mut held_client,
                seed,
            );
            // A settle drain can itself request the production resync (host
            // below-horizon late input). That recovery runs before the
            // boundary comparison, exactly as a live session resyncs before
            // its next hash boundary.
            if link.faults().reconnect_requested {
                link.faults_mut().reconnect_requested = false;
                soak_reconnect(
                    &mut host,
                    &mut client,
                    &mut link,
                    &mut held_host,
                    &mut held_client,
                    seed,
                );
                report.recoveries += 1;
                link.faults_mut().reset_segment();
            }
            // Consume due hash comparisons: a present local hash must match.
            let current = client.timeline.current_frame();
            for (compared_frame, remote, local) in
                client.timeline.network_mut().take_due_comparisons(current)
            {
                if let Some(local) = local {
                    assert_eq!(
                        local, remote,
                        "soak seed {seed}: StateHash lane mismatch at frame {compared_frame}"
                    );
                }
            }
            if !soak_hashes_equal(&host, &client) {
                assert!(
                    link.faults().explains_mismatch(verified_frame, now),
                    "soak seed {seed}: unexplained DESYNC at frame {now} (verified at {verified_frame}); recorded fault targets {:?}",
                    link.faults().fault_targets
                );
                soak_reconnect(
                    &mut host,
                    &mut client,
                    &mut link,
                    &mut held_host,
                    &mut held_client,
                    seed,
                );
                report.recoveries += 1;
                link.faults_mut().reset_segment();
            }
            verified_frame = now;
            assert!(
                soak_hashes_equal(&host, &client),
                "soak seed {seed}: hashes diverge at settled boundary frame {now}"
            );
        }
    }
    if inject_modal {
        assert!(modal_done, "soak seed {seed}: modal phase never ran");
        assert_eq!(host.opened.len(), 1);
        assert_eq!(host.opened, client.opened);
    }
    if inject_disconnect {
        assert!(
            disconnect_done,
            "soak seed {seed}: disconnect never injected"
        );
    }
    assert_eq!(host.net().session_seats().mask(), 0b11);
    assert_eq!(
        host.manager.engine.hero_selection(PlayerId(1)),
        client.manager.engine.hero_selection(PlayerId(1))
    );
    let state = link.faults();
    report.dropped_gameplay = state.dropped_gameplay;
    report.duplicated_gameplay = state.duplicated_gameplay;
    report.dropped_advisory = state.dropped_advisory;
    report.delivered = state.delivered;
    report
}

#[test]
fn soak_zero_fault_baseline_completes_with_equality() {
    let started = std::time::Instant::now();
    let report = run_soak(0, 600, FaultConfig::ZERO, true, false);
    eprintln!("soak baseline: {:?} {:?}", started.elapsed(), report);
    assert_eq!(report.frames_run, 600);
    assert_eq!(report.dropped_gameplay, 0);
    assert_eq!(report.duplicated_gameplay, 0);
    assert_eq!(report.recoveries, 0);
}

#[test]
fn soak_disconnect_reconnect_preserves_seats_and_selection() {
    let config = FaultConfig {
        control_delay_max_pumps: 3,
        gameplay_delay_max_pumps: 2,
        gameplay_drop_pct: 0.0,
        gameplay_dup_pct: 0.0,
        advisory_drop_pct: 0.1,
        modal_dup_pct: 0.25,
    };
    let report = run_soak(42, 400, config, false, true);
    assert_eq!(report.injected_disconnects, 1);
    assert!(
        report.recoveries >= 1,
        "disconnect must recover: {report:?}"
    );
}

#[test]
fn soak_fault_matrix_seeds_0_to_19() {
    for seed in 0..20u64 {
        let started = std::time::Instant::now();
        let config = soak_fault_config(seed);
        eprintln!("soak seed {seed}: config={config:?}");
        let report = run_soak(seed, 600, config, true, true);
        eprintln!(
            "soak seed {seed}: {:?} config={config:?} dropped={} dup={} adv_dropped={} recoveries={}",
            started.elapsed(),
            report.dropped_gameplay,
            report.duplicated_gameplay,
            report.dropped_advisory,
            report.recoveries
        );
        assert_eq!(report.frames_run, 600, "soak seed {seed}");
        assert!(
            report.recoveries >= 1,
            "soak seed {seed}: injected disconnect must recover"
        );
    }
}

#[test]
fn soak_fault_config_and_lanes_are_deterministic() {
    assert_eq!(soak_fault_config(7), soak_fault_config(7));
    assert_ne!(soak_fault_config(7), soak_fault_config(8));
    assert_eq!(soak_fault_config(0), FaultConfig::ZERO);
    let input = NetEvent::Input {
        server_frame: 0,
        origin_frame: 0,
        target_frame: 2,
        input: PlayerInput::new(PlayerId::HOST, PlayerCommand::Noop),
    };
    assert_eq!(lane_of(&input), Lane::Gameplay);
    assert_eq!(
        lane_of(&NetEvent::BeginSim {
            frame: 1,
            start_epoch_ms: 0
        }),
        Lane::Control
    );
    let decision = NetEvent::ModalDecision(ModalDecision {
        instance: ModalInstanceId {
            session_id: MultiplayerSessionId([1; 32]),
            opened_frame: 133,
            occurrence: 1,
        },
        kind: ModalKind::PopupText { text_id: 1 },
        result: DialogResult::Completed,
        decision_frame: 133,
    });
    assert_eq!(lane_of(&decision), Lane::Modal);
    assert_eq!(
        lane_of(&NetEvent::PeerStateHash(
            robin_engine::multiplayer::StateHashReport {
                frame: 25,
                hash: Some(1),
                clock_frame: None,
                ms_until_next_frame: None,
            }
        )),
        Lane::Advisory
    );
}
