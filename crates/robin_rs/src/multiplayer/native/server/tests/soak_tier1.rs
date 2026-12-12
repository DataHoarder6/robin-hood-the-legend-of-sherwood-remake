//! Tier-1 soak: seeded fault injection around the REAL iroh transport.
//!
//! Tier-0 (`game_session::multiplayer::story_regression::soak_*`) injects
//! faults into a synthetic in-process `Link` around two real engines. This
//! module instead wraps the std-mpsc channel ends that sit immediately
//! outside `spawn_outgoing_bridge` (`multiplayer/native.rs:317`): the
//! transport receives `proxy.transport_out_rx` where production receives the
//! game-loop `Receiver<NetOutbound>`, and sends `NetEvent`s to
//! `proxy.transport_in_tx` where production sends to the game loop's
//! `Sender<NetEvent>`. Everything between the proxy and the far peer is the
//! production stack unchanged: iroh/QUIC loopback, length-prefixed framing,
//! server seat claiming, `bounded_input_target_frame` stamping, broadcast
//! fan-out, and the client session's reconnect loop. No processes, no game
//! data, no engine: the test harness *is* the game loop at the channel ends,
//! which is the same level existing real-iroh transport tests assert at.
//!
//! Fault model (seeded `fastrand`, pump-driven, no wall-clock decisions):
//!
//! - Control lane (`BeginSim`, `InitialSnapshot`, snapshot transitions,
//!   coop-pause, seat/mission/content lifecycle, `Fatal`): delay only,
//!   FIFO-clamped per direction. Never dropped, duplicated or reordered.
//! - Modal lane: delay + duplication, FIFO-clamped (Tier-0 rules; the modal
//!   session dedups by instance in production).
//! - Gameplay lane (`Input`/`BroadcastInput`): delay (= reorder within
//!   `reorder_window` pumps, recovered by the target-frame queue in the game
//!   layer) and duplication. Loss is *never* a silent inbound drop, because
//!   production has no retransmit for a stamped `BroadcastInput` — the only
//!   recovery is disconnect + snapshot reconnect, exercised for real by
//!   `soak_tier1_late_input_beyond_horizon_reconnects_from_snapshot` and
//!   `soak_tier1_host_relaunch_same_key_reclaims_seat`. The one modeled
//!   silent loss is *pre-stamp outbound* loss: the input never reaches the
//!   server, so no peer can diverge; the ledger accounts it exactly.
//! - Advisory lane (state hash, chat notes, latency, cursors): drop/dup/delay
//!   freely; received copies must be byte-identical to what was sent.
//!
//! Why control FIFO-clamping is not hiding a bug: production runs one
//! bidirectional QUIC stream per peer, and QUIC delivers a stream reliably
//! and in order. The server queues `Welcome` -> `InitialSnapshot` ->
//! ... -> `BeginSim` on one writer queue feeding that one stream, and the
//! client reader forwards frames in read order, so `BeginSim` can never
//! overtake the snapshot that precedes it on the wire. The documented
//! game-layer Fatal (`AdmissionOrdering`, game_session admission) for
//! BeginSim-before-snapshot is therefore unreachable through the real
//! transport; Tier-1 instead asserts the clamp invariant directly (unit
//! test below + captured-vs-delivered control order in the matrix), exactly
//! as Tier-0 does. Injecting control reorder here would test a fault QUIC
//! makes impossible, not production behavior.
//!
//! The proxy is pump-driven like Tier-0: `pump()` captures whatever the
//! channels currently hold, schedules it under the seeded config, and
//! delivers due items. Because the harness waits on real iroh I/O, waits
//! pump every proxy between existing-style bounded `recv_timeout` slices
//! (15 s deadlines like the neighboring transport tests); pump counts —
//! never elapsed time — decide fault delays.
//!
//! Adding a seed: extend the `0..8` range in
//! `soak_tier1_fault_matrix_seeds_0_to_7`; `Tier1FaultConfig::for_seed`
//! derives the whole fault config deterministically from the seed, so a
//! failure reproduces from the seed alone. Assertions are written against
//! the proxy ledger (recorded drops/duplications), never against hoped-for
//! RNG outcomes, so new seeds need no expectation tuning.

use super::super::super::server_protocol::bounded_input_target_frame;
use super::super::{
    await_peer_close_before_close, connect_client_with_key, start_server_inner,
    start_server_with_key,
};
use crate::multiplayer::{
    ClientHandle, MultiplayerCampaignSession, ServerChannels, ServerConfig, ServerHandle,
};
use robin_engine::multiplayer::{NetEvent, NetOutbound, StateHashReport};
use robin_engine::player_command::{PlayerCommand, PlayerId, PlayerInput};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

const TIER1_SNAPSHOT_FRAME: u32 = 100;
const TIER1_WAIT: Duration = Duration::from_secs(15);
/// Test-side model of the production timeline rollback-horizon check
/// (`game_session::multiplayer` drain): an input whose target is more than
/// this many frames behind the receiving frame demands a snapshot reconnect
/// instead of a splice. Production's horizon is the rewind buffer's oldest
/// retained frame; Tier-0/timeline tests cover that derivation. Tier-1
/// covers the transport half of the contract the decision triggers.
const TIER1_TEST_ROLLBACK_HORIZON: u32 = 1_000;

// ─── Fault config + lanes ─────────────────────────────────────────

/// Seeded fault parameters for one Tier-1 run. Pure function of the seed
/// (see [`Tier1FaultConfig::for_seed`]); seed 0 is the zero-fault baseline.
/// Lane rules decide where each knob applies (module doc).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tier1FaultConfig {
    /// Max delay (pumps) for control/modal/advisory items.
    delay_msgs: u32,
    /// Loss probability: advisory everywhere, gameplay *outbound only*
    /// (pre-stamp). Gameplay inbound and control/modal never drop.
    drop_pct: f64,
    /// Duplication probability: gameplay, modal and advisory. Control never.
    dup_pct: f64,
    /// Max delay (pumps) — hence the reorder bound — for gameplay items.
    reorder_window: u32,
}

impl Tier1FaultConfig {
    const ZERO: Self = Self {
        delay_msgs: 0,
        drop_pct: 0.0,
        dup_pct: 0.0,
        reorder_window: 0,
    };

    fn for_seed(seed: u64) -> Self {
        if seed == 0 {
            return Self::ZERO;
        }
        let mut rng = fastrand::Rng::with_seed(
            0x5449_4552_3146_4155 ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15),
        );
        let pick = |rng: &mut fastrand::Rng, values: &[f64]| values[rng.usize(0..values.len())];
        Self {
            delay_msgs: rng.u32(1..=3),
            drop_pct: pick(&mut rng, &[0.0, 0.05, 0.15, 0.25]),
            dup_pct: pick(&mut rng, &[0.05, 0.1, 0.2]),
            reorder_window: rng.u32(2..=6),
        }
    }
}

/// Delivery lane of a channel item, mirroring Tier-0's `lane_of`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier1Lane {
    Control,
    Modal,
    Gameplay,
    Advisory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tier1Direction {
    Inbound,
    Outbound,
}

fn lane_of_event(event: &NetEvent) -> Tier1Lane {
    match event {
        NetEvent::Input { .. } => Tier1Lane::Gameplay,
        NetEvent::ModalProgress(_)
        | NetEvent::ModalDecision(_)
        | NetEvent::ModalProposal { .. } => Tier1Lane::Modal,
        NetEvent::PeerStateHash(_)
        | NetEvent::Latency { .. }
        | NetEvent::Note(_)
        | NetEvent::TeammateCursor { .. } => Tier1Lane::Advisory,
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
        | NetEvent::Fatal(_) => Tier1Lane::Control,
    }
}

fn lane_of_outbound(outbound: &NetOutbound) -> Tier1Lane {
    match outbound {
        NetOutbound::Input { .. } => Tier1Lane::Gameplay,
        NetOutbound::ModalProposal(_)
        | NetOutbound::ModalDecision(_)
        | NetOutbound::ModalProgress(_) => Tier1Lane::Modal,
        NetOutbound::Latency { .. }
        | NetOutbound::Chat { .. }
        | NetOutbound::StateHash(_)
        | NetOutbound::Cursor { .. } => Tier1Lane::Advisory,
        // ReadyToSim, InitialSnapshot, coop-pause, snapshot transitions and
        // snapshot-reconnect requests are all control publications.
        _ => Tier1Lane::Control,
    }
}

/// Stable text key for one inbound item, precise for lanes tests normalize
/// or compare (gameplay/advisory/control lifecycle).
fn event_key(event: &NetEvent) -> String {
    match event {
        NetEvent::Input {
            server_frame,
            origin_frame,
            target_frame,
            input,
        } => format!(
            "Input|{server_frame}|{origin_frame}|{target_frame}|{}|{:?}",
            input.player_id.0, input.command
        ),
        NetEvent::Note(text) => format!("Note|{text}"),
        NetEvent::PeerStateHash(report) => format!(
            "StateHash|{}|{:?}|{:?}|{:?}",
            report.frame, report.hash, report.clock_frame, report.ms_until_next_frame
        ),
        NetEvent::Latency { from, nonce, reply } => format!("Latency|{}|{nonce}|{reply}", from.0),
        NetEvent::AssignedLocalSeat(seat) => format!("Assigned|{}", seat.0),
        NetEvent::InitialSnapshot {
            frame,
            engine_bytes,
            assets_digest: _,
        } => {
            format!("InitialSnapshot|{frame}|{}", engine_bytes.len())
        }
        NetEvent::BeginSim {
            frame,
            start_epoch_ms,
        } => format!("BeginSim|{frame}|{start_epoch_ms}"),
        NetEvent::Disconnected => "Disconnected".into(),
        NetEvent::Reconnected => "Reconnected".into(),
        other => format!("{other:?}"),
    }
}

fn outbound_key(seat: u8, outbound: &NetOutbound) -> String {
    match outbound {
        NetOutbound::Input {
            origin_frame,
            command,
        } => format!("Input|{seat}|{origin_frame}|{command:?}"),
        NetOutbound::Chat { text } => format!("Chat|{seat}|{text}"),
        NetOutbound::StateHash(report) => format!(
            "StateHash|{seat}|{}|{:?}|{:?}|{:?}",
            report.frame, report.hash, report.clock_frame, report.ms_until_next_frame
        ),
        NetOutbound::ReadyToSim { frame } => format!("ReadyToSim|{seat}|{frame}"),
        other => format!("{other:?}"),
    }
}

fn event_gameplay(event: &NetEvent) -> Option<(u32, u32, u32, u8, String)> {
    let NetEvent::Input {
        server_frame,
        origin_frame,
        target_frame,
        input,
    } = event
    else {
        return None;
    };
    Some((
        *target_frame,
        *origin_frame,
        *server_frame,
        input.player_id.0,
        format!("{:?}", input.command),
    ))
}

// ─── The proxy ────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Tier1Capture {
    lane: Tier1Lane,
    key: String,
    dropped: bool,
    duplicate_extra: bool,
    gameplay_origin: Option<u32>,
}

struct Tier1Scheduled<T> {
    item: T,
    deliver_at_pump: u64,
    seq: u64,
    duplicate: bool,
}

/// Pump-driven fault-injecting proxy for one peer's two channel directions.
///
/// Constructed around the production transport ends: the transport gets
/// `transport_in_tx`/`transport_out_rx`; the test game loop gets
/// `game_in_rx`/`game_out_tx`. Nothing in production code is aware of it.
struct Tier1Proxy {
    config: Tier1FaultConfig,
    seat: u8,
    rng_inbound: fastrand::Rng,
    rng_outbound: fastrand::Rng,
    pump_count: u64,
    inbound_from_transport_rx: Receiver<NetEvent>,
    inbound_to_game_tx: Sender<NetEvent>,
    outbound_from_game_rx: Receiver<NetOutbound>,
    outbound_to_transport_tx: Sender<NetOutbound>,
    scheduled_inbound: Vec<Tier1Scheduled<NetEvent>>,
    scheduled_outbound: Vec<Tier1Scheduled<NetOutbound>>,
    control_floor_inbound: u64,
    control_floor_outbound: u64,
    modal_floor_inbound: u64,
    modal_floor_outbound: u64,
    next_seq_inbound: u64,
    next_seq_outbound: u64,
    inbound_captures: Vec<Tier1Capture>,
    outbound_captures: Vec<Tier1Capture>,
}

impl Tier1Proxy {
    #[allow(clippy::type_complexity)]
    fn new(
        config: Tier1FaultConfig,
        seed: u64,
        seat: u8,
    ) -> (
        Self,
        Sender<NetEvent>,
        Receiver<NetOutbound>,
        Receiver<NetEvent>,
        Sender<NetOutbound>,
    ) {
        let (transport_in_tx, inbound_from_transport_rx) = channel::<NetEvent>();
        let (inbound_to_game_tx, game_in_rx) = channel::<NetEvent>();
        let (game_out_tx, outbound_from_game_rx) = channel::<NetOutbound>();
        let (outbound_to_transport_tx, transport_out_rx) = channel::<NetOutbound>();
        let salt = u64::from(seat).wrapping_mul(0x2545_F491_4F6C_DD1D);
        let proxy = Self {
            config,
            seat,
            rng_inbound: fastrand::Rng::with_seed(seed ^ 0x5449_4552_3149_4E42 ^ salt),
            rng_outbound: fastrand::Rng::with_seed(seed ^ 0x5449_4552_314F_5554 ^ salt),
            pump_count: 0,
            inbound_from_transport_rx,
            inbound_to_game_tx,
            outbound_from_game_rx,
            outbound_to_transport_tx,
            scheduled_inbound: Vec::new(),
            scheduled_outbound: Vec::new(),
            control_floor_inbound: 0,
            control_floor_outbound: 0,
            modal_floor_inbound: 0,
            modal_floor_outbound: 0,
            next_seq_inbound: 0,
            next_seq_outbound: 0,
            inbound_captures: Vec::new(),
            outbound_captures: Vec::new(),
        };
        (
            proxy,
            transport_in_tx,
            transport_out_rx,
            game_in_rx,
            game_out_tx,
        )
    }

    /// One fault decision. Draw order within a lane is fixed so a seed
    /// reproduces exactly; direction only changes the gameplay drop draw.
    fn fault_outcome(
        config: Tier1FaultConfig,
        lane: Tier1Lane,
        direction: Tier1Direction,
        rng: &mut fastrand::Rng,
    ) -> (bool, bool, u64) {
        match lane {
            Tier1Lane::Control => (false, false, u64::from(rng.u32(0..=config.delay_msgs))),
            Tier1Lane::Modal => {
                let duplicate = rng.f64() < config.dup_pct;
                (false, duplicate, u64::from(rng.u32(0..=config.delay_msgs)))
            }
            Tier1Lane::Gameplay => {
                // Inbound gameplay loss is never modeled here: see module
                // doc. Outbound (pre-stamp) loss means "never submitted".
                let dropped = direction == Tier1Direction::Outbound && rng.f64() < config.drop_pct;
                let duplicate = !dropped && rng.f64() < config.dup_pct;
                (
                    dropped,
                    duplicate,
                    u64::from(rng.u32(0..=config.reorder_window)),
                )
            }
            Tier1Lane::Advisory => {
                let dropped = rng.f64() < config.drop_pct;
                let delay = u64::from(rng.u32(0..=config.delay_msgs));
                if dropped {
                    (true, false, delay)
                } else {
                    (false, rng.f64() < config.dup_pct, delay)
                }
            }
        }
    }

    /// Capture everything currently queued in both directions, then
    /// deliver what is due at this pump.
    fn pump(&mut self) {
        self.pump_count += 1;
        let mut inbound = Vec::new();
        while let Ok(event) = self.inbound_from_transport_rx.try_recv() {
            inbound.push(event);
        }
        for event in inbound {
            self.schedule_inbound(event);
        }
        let mut outbound = Vec::new();
        while let Ok(msg) = self.outbound_from_game_rx.try_recv() {
            outbound.push(msg);
        }
        for msg in outbound {
            self.schedule_outbound(msg);
        }
        self.deliver_due_inbound();
        self.deliver_due_outbound();
    }

    fn schedule_inbound(&mut self, event: NetEvent) {
        let lane = lane_of_event(&event);
        let (dropped, duplicate, delay) = Self::fault_outcome(
            self.config,
            lane,
            Tier1Direction::Inbound,
            &mut self.rng_inbound,
        );
        let mut deliver_at = self.pump_count + delay;
        match lane {
            Tier1Lane::Control => {
                deliver_at = deliver_at.max(self.control_floor_inbound);
                self.control_floor_inbound = deliver_at;
            }
            Tier1Lane::Modal => {
                deliver_at = deliver_at.max(self.modal_floor_inbound);
                self.modal_floor_inbound = deliver_at;
            }
            _ => {}
        }
        let seq = self.next_seq_inbound;
        self.next_seq_inbound += 1;
        let gameplay = event_gameplay(&event);
        self.inbound_captures.push(Tier1Capture {
            lane,
            key: event_key(&event),
            dropped,
            duplicate_extra: duplicate && !dropped,
            gameplay_origin: gameplay.map(|(_, origin, _, _, _)| origin),
        });
        if dropped {
            return;
        }
        self.scheduled_inbound.push(Tier1Scheduled {
            item: event,
            deliver_at_pump: deliver_at,
            seq,
            duplicate,
        });
    }

    fn schedule_outbound(&mut self, outbound: NetOutbound) {
        let lane = lane_of_outbound(&outbound);
        let (dropped, duplicate, delay) = Self::fault_outcome(
            self.config,
            lane,
            Tier1Direction::Outbound,
            &mut self.rng_outbound,
        );
        let mut deliver_at = self.pump_count + delay;
        match lane {
            Tier1Lane::Control => {
                deliver_at = deliver_at.max(self.control_floor_outbound);
                self.control_floor_outbound = deliver_at;
            }
            Tier1Lane::Modal => {
                deliver_at = deliver_at.max(self.modal_floor_outbound);
                self.modal_floor_outbound = deliver_at;
            }
            _ => {}
        }
        let seq = self.next_seq_outbound;
        self.next_seq_outbound += 1;
        let gameplay_origin = match &outbound {
            NetOutbound::Input { origin_frame, .. } => Some(*origin_frame),
            _ => None,
        };
        self.outbound_captures.push(Tier1Capture {
            lane,
            key: outbound_key(self.seat, &outbound),
            dropped,
            duplicate_extra: duplicate && !dropped,
            gameplay_origin,
        });
        if dropped {
            return;
        }
        self.scheduled_outbound.push(Tier1Scheduled {
            item: outbound,
            deliver_at_pump: deliver_at,
            seq,
            duplicate,
        });
    }

    fn deliver_due_inbound(&mut self) {
        let pump = self.pump_count;
        let mut due: Vec<Tier1Scheduled<NetEvent>> = Vec::new();
        let mut pending: Vec<Tier1Scheduled<NetEvent>> = Vec::new();
        for item in self.scheduled_inbound.drain(..) {
            if item.deliver_at_pump <= pump {
                due.push(item);
            } else {
                pending.push(item);
            }
        }
        self.scheduled_inbound = pending;
        // (due pump, capture order): control/modal deliver_at is already
        // monotonic in capture order by the FIFO floor, so this sort can
        // never reorder those lanes; gameplay may reorder within window.
        due.sort_by_key(|item| (item.deliver_at_pump, item.seq));
        for item in due {
            if item.duplicate {
                let _ = self.inbound_to_game_tx.send(item.item.clone());
            }
            let _ = self.inbound_to_game_tx.send(item.item);
        }
    }

    fn deliver_due_outbound(&mut self) {
        let pump = self.pump_count;
        let mut due: Vec<Tier1Scheduled<NetOutbound>> = Vec::new();
        let mut pending: Vec<Tier1Scheduled<NetOutbound>> = Vec::new();
        for item in self.scheduled_outbound.drain(..) {
            if item.deliver_at_pump <= pump {
                due.push(item);
            } else {
                pending.push(item);
            }
        }
        self.scheduled_outbound = pending;
        due.sort_by_key(|item| (item.deliver_at_pump, item.seq));
        for item in due {
            if item.duplicate {
                let _ = self.outbound_to_transport_tx.send(item.item.clone());
            }
            let _ = self.outbound_to_transport_tx.send(item.item);
        }
    }

    fn queues_empty(&self) -> bool {
        self.scheduled_inbound.is_empty() && self.scheduled_outbound.is_empty()
    }

    fn inbound_gameplay_capture_keys(&self) -> Vec<String> {
        self.inbound_captures
            .iter()
            .filter(|c| c.lane == Tier1Lane::Gameplay && !c.dropped)
            .map(|c| c.key.clone())
            .collect()
    }

    fn inbound_dup_extra_keys(&self, lane: Tier1Lane) -> Vec<String> {
        self.inbound_captures
            .iter()
            .filter(|c| c.lane == lane && c.duplicate_extra)
            .map(|c| c.key.clone())
            .collect()
    }

    fn outbound_gameplay_capture_count(&self) -> usize {
        self.outbound_captures
            .iter()
            .filter(|c| c.lane == Tier1Lane::Gameplay)
            .count()
    }

    /// Origins the server will ever see from this proxy: captured minus
    /// dropped, plus one extra per duplicated capture, sorted.
    fn outbound_surviving_gameplay_origins(&self) -> Vec<u32> {
        let mut origins = Vec::new();
        for capture in &self.outbound_captures {
            if capture.lane != Tier1Lane::Gameplay || capture.dropped {
                continue;
            }
            if let Some(origin) = capture.gameplay_origin {
                origins.push(origin);
                if capture.duplicate_extra {
                    origins.push(origin);
                }
            }
        }
        origins.sort_unstable();
        origins
    }

    fn outbound_surviving_gameplay_count(&self) -> usize {
        self.outbound_surviving_gameplay_origins().len()
    }
}

// ─── Test game-loop session over the real transport ───────────────

struct Tier1Peer {
    proxy: Tier1Proxy,
    game_in_rx: Receiver<NetEvent>,
    game_out_tx: Sender<NetOutbound>,
    log: Vec<NetEvent>,
}

fn peer_from_proxy(
    proxy: Tier1Proxy,
    game_in_rx: Receiver<NetEvent>,
    game_out_tx: Sender<NetOutbound>,
) -> Tier1Peer {
    Tier1Peer {
        proxy,
        game_in_rx,
        game_out_tx,
        log: Vec::new(),
    }
}

struct Tier1Session {
    server: ServerHandle,
    clients: Vec<ClientHandle>,
    peers: Vec<Tier1Peer>,
    frame_cursor: Arc<AtomicU32>,
    #[allow(dead_code)]
    snapshot_slot: Arc<StdMutex<Option<(u32, Vec<u8>)>>>,
    snapshot_bytes: Vec<u8>,
    seed: u64,
    config: Tier1FaultConfig,
}

impl Tier1Session {
    fn from_parts(
        server: ServerHandle,
        host_peer: Tier1Peer,
        frame_cursor: Arc<AtomicU32>,
        snapshot_slot: Arc<StdMutex<Option<(u32, Vec<u8>)>>>,
        snapshot_bytes: Vec<u8>,
        seed: u64,
        config: Tier1FaultConfig,
    ) -> Self {
        Self {
            server,
            clients: Vec::new(),
            peers: vec![host_peer],
            frame_cursor,
            snapshot_slot,
            snapshot_bytes,
            seed,
            config,
        }
    }

    fn start_leaked(
        seed: u64,
        config: Tier1FaultConfig,
        expected_players: u32,
        snapshot_frame: u32,
    ) -> Self {
        let snapshot_bytes =
            format!("tier1-snapshot-seed-{seed}-frame-{snapshot_frame}").into_bytes();
        let snapshot_slot = Arc::new(StdMutex::new(Some((
            snapshot_frame,
            snapshot_bytes.clone(),
        ))));
        let frame_cursor = Arc::new(AtomicU32::new(snapshot_frame));
        let (proxy, transport_in_tx, transport_out_rx, game_in_rx, game_out_tx) =
            Tier1Proxy::new(config, seed, 0);
        let server = start_server_with_key(
            iroh::SecretKey::generate(),
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "Dem_Lei_MP".into(),
                mission_seed: 700 + seed,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: None,
                expected_players,
                browser_join_enabled: false,
            },
            ServerChannels {
                incoming_tx: transport_in_tx,
                outgoing_rx: transport_out_rx,
                frame_cursor: Arc::clone(&frame_cursor),
                initial_snapshot: Arc::clone(&snapshot_slot),
                // Raw-transport peers don't run the mission-session gate;
                // seal a placeholder digest so the A2 opening check passes.
                assets_digest: Arc::new(StdMutex::new(Some([0; 32]))),
                initial_snapshot_signal: Default::default(),
                session_seats: Default::default(),
            },
            None,
        )
        .expect("tier1 host start");
        Self::from_parts(
            server,
            peer_from_proxy(proxy, game_in_rx, game_out_tx),
            frame_cursor,
            snapshot_slot,
            snapshot_bytes,
            seed,
            config,
        )
    }

    fn add_client(&mut self, nickname: &str, expected_seat: u8) {
        self.add_client_with_key(iroh::SecretKey::generate(), nickname, expected_seat);
    }

    fn add_client_with_key(&mut self, key: iroh::SecretKey, nickname: &str, expected_seat: u8) {
        let expected_seat = u32::from(expected_seat);
        let (proxy, transport_in_tx, transport_out_rx, game_in_rx, game_out_tx) = Tier1Proxy::new(
            self.config,
            self.seed,
            u8::try_from(expected_seat).expect("seat fits u8"),
        );
        let handle = connect_client_with_key(
            key,
            self.server.connect_string(),
            nickname.to_string(),
            transport_in_tx,
            transport_out_rx,
        )
        .expect("tier1 client connect");
        self.clients.push(handle);
        self.peers
            .push(peer_from_proxy(proxy, game_in_rx, game_out_tx));
        let idx = self.peers.len() - 1;
        self.wait_for(idx, "AssignedLocalSeat", move |log| {
            log.iter().any(|event| {
                matches!(event, NetEvent::AssignedLocalSeat(seat) if u32::from(seat.0) == expected_seat)
            })
        });
        let snapshot_frame = TIER1_SNAPSHOT_FRAME;
        let snapshot_bytes = self.snapshot_bytes.clone();
        self.wait_for(idx, "InitialSnapshot", move |log| {
            log.iter().any(|event| {
                matches!(
                    event,
                    NetEvent::InitialSnapshot { frame, engine_bytes, assets_digest: _ }
                        if *frame == snapshot_frame && *engine_bytes == snapshot_bytes
                )
            })
        });
    }

    fn pump_all(&mut self) {
        for peer in &mut self.peers {
            peer.proxy.pump();
        }
    }

    fn drain_peer(&mut self, idx: usize) -> usize {
        let mut drained = Vec::new();
        while let Ok(event) = self.peers[idx].game_in_rx.try_recv() {
            drained.push(event);
        }
        let count = drained.len();
        self.peers[idx].log.extend(drained);
        count
    }

    fn drain_all(&mut self) -> usize {
        let mut total = 0;
        for idx in 0..self.peers.len() {
            total += self.drain_peer(idx);
        }
        total
    }

    /// Bounded polling in the neighboring transport tests' style: pump the
    /// proxies, drain every game channel into its log, then block one
    /// short `recv_timeout` slice on the awaited peer. Fault delays are
    /// counted in pumps; the deadline only bounds the wait itself.
    fn wait_for(&mut self, idx: usize, what: &str, mut pred: impl FnMut(&[NetEvent]) -> bool) {
        let deadline = Instant::now() + TIER1_WAIT;
        loop {
            self.pump_all();
            self.drain_all();
            if pred(&self.peers[idx].log) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "tier1 seed {}: timed out after {TIER1_WAIT:?} waiting for {what} on peer {idx}; \
                     log_tail={:?} inbound_captures={} outbound_captures={}",
                    self.seed,
                    self.peers[idx]
                        .log
                        .iter()
                        .rev()
                        .take(24)
                        .map(event_key)
                        .collect::<Vec<_>>(),
                    self.peers[idx].proxy.inbound_captures.len(),
                    self.peers[idx].proxy.outbound_captures.len(),
                );
            }
            match self.peers[idx]
                .game_in_rx
                .recv_timeout(Duration::from_millis(5))
            {
                Ok(event) => self.peers[idx].log.push(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// Pump until every proxy queue is empty and a few consecutive
    /// drain rounds see nothing new. Bounded by the same deadline style.
    fn settle(&mut self, what: &str) {
        let deadline = Instant::now() + TIER1_WAIT;
        let mut quiet_rounds = 0u32;
        loop {
            self.pump_all();
            let drained = self.drain_all();
            let queues_empty = self.peers.iter().all(|peer| peer.proxy.queues_empty());
            if queues_empty && drained == 0 {
                quiet_rounds += 1;
                if quiet_rounds >= 4 {
                    return;
                }
            } else {
                quiet_rounds = 0;
            }
            if Instant::now() >= deadline {
                panic!(
                    "tier1 seed {}: settle ({what}) exceeded {TIER1_WAIT:?}; \
                     queues_empty={queues_empty} drained={drained}",
                    self.seed
                );
            }
            match self.peers[0]
                .game_in_rx
                .recv_timeout(Duration::from_millis(5))
            {
                Ok(event) => self.peers[0].log.push(event),
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
            }
        }
    }

    fn send(&mut self, peer_idx: usize, outbound: NetOutbound) {
        self.peers[peer_idx]
            .game_out_tx
            .send(outbound)
            .expect("tier1 game outbound channel open");
    }

    /// Host ready -> server admits provisional seats (ConnectSeat echoes)
    /// -> every client ready -> the ready barrier releases BeginSim to all.
    fn begin_all(&mut self, snapshot_frame: u32) {
        self.send(
            0,
            NetOutbound::ReadyToSim {
                frame: snapshot_frame,
            },
        );
        for seat in 1..self.peers.len() {
            let seat_number = seat as u8;
            self.wait_for(0, "ConnectSeat admission", move |log| {
                log.iter().any(|event| {
                    matches!(
                        event,
                        NetEvent::Input { input, .. }
                            if matches!(
                                &input.command,
                                PlayerCommand::ConnectSeat { player_id, .. }
                                    if player_id.0 == seat_number
                            )
                    )
                })
            });
        }
        for idx in 1..self.peers.len() {
            self.send(
                idx,
                NetOutbound::ReadyToSim {
                    frame: snapshot_frame,
                },
            );
        }
        for idx in 0..self.peers.len() {
            self.wait_for(idx, "BeginSim", move |log| {
                log.iter().any(|event| {
                    matches!(event, NetEvent::BeginSim { frame, .. } if *frame == snapshot_frame)
                })
            });
        }
    }

    fn wait_outbound_gameplay_captured(&mut self, peer_idx: usize, expected: usize) {
        let deadline = Instant::now() + TIER1_WAIT;
        loop {
            self.pump_all();
            self.drain_all();
            if self.peers[peer_idx].proxy.outbound_gameplay_capture_count() >= expected {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "tier1 seed {}: outbound gameplay captures for peer {peer_idx} \
                     never reached {expected}",
                    self.seed
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn shutdown(&mut self) {
        for client in &mut self.clients {
            client.shutdown();
        }
        self.server.shutdown();
    }
}

fn count_keys(keys: &[String]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for key in keys {
        *counts.entry(key.clone()).or_default() += 1;
    }
    counts
}

/// Gameplay tuples in a game log, minus the peer proxy's recorded inbound
/// duplicate extras. Panics if the ledger claims an extra the log lacks:
/// that disagreement is itself a proxy bug the suite must surface.
fn normalized_gameplay(peer: &Tier1Peer) -> Vec<(u32, u32, u32, u8, String)> {
    let mut tuples: Vec<(u32, u32, u32, u8, String)> =
        peer.log.iter().filter_map(event_gameplay).collect();
    for extra in peer.proxy.inbound_dup_extra_keys(Tier1Lane::Gameplay) {
        // Tuples stringify back to exactly the capture key; find by key.
        let pos = tuples.iter().position(|tuple| {
            format!(
                "Input|{}|{}|{}|{}|{}",
                tuple.2, tuple.1, tuple.0, tuple.3, tuple.4
            ) == extra
        });
        match pos {
            Some(pos) => {
                tuples.remove(pos);
            }
            None => panic!("tier1: proxy recorded a duplicate extra the game log lacks: {extra}"),
        }
    }
    tuples
}

/// Saturating normalized count for wait predicates: extra copies still in
/// flight must not panic a poll.
fn normalized_gameplay_count(peer: &Tier1Peer) -> usize {
    let mut counts = count_keys(
        &peer
            .log
            .iter()
            .filter(|event| matches!(event, NetEvent::Input { .. }))
            .map(event_key)
            .collect::<Vec<_>>(),
    );
    for extra in peer.proxy.inbound_dup_extra_keys(Tier1Lane::Gameplay) {
        if let Some(count) = counts.get_mut(&extra) {
            *count = count.saturating_sub(1);
        }
    }
    counts.values().sum()
}

fn first_index_where(
    log: &[NetEvent],
    from: usize,
    mut pred: impl FnMut(&NetEvent) -> bool,
) -> Option<usize> {
    log.iter()
        .enumerate()
        .skip(from)
        .find_map(|(idx, event)| pred(event).then_some(idx))
}

fn assert_no_fatal(log: &[NetEvent], seed: u64, who: &str) {
    for event in log {
        if let NetEvent::Fatal(fatal) = event {
            panic!("tier1 seed {seed}: {who} received an unexpected Fatal: {fatal}");
        }
    }
}

// ─── Unit tests: config, lanes, proxy scheduling ──────────────────

#[test]
fn soak_tier1_fault_config_and_lane_rules_are_deterministic() {
    assert_eq!(Tier1FaultConfig::for_seed(0), Tier1FaultConfig::ZERO);
    assert_eq!(Tier1FaultConfig::for_seed(7), Tier1FaultConfig::for_seed(7));
    assert_ne!(Tier1FaultConfig::for_seed(7), Tier1FaultConfig::for_seed(8));
    for seed in 1..8u64 {
        let config = Tier1FaultConfig::for_seed(seed);
        assert!(config.delay_msgs <= 3, "{config:?}");
        assert!(config.drop_pct <= 0.25, "{config:?}");
        assert!(config.dup_pct <= 0.2, "{config:?}");
        assert!((2..=6).contains(&config.reorder_window), "{config:?}");
    }
    let input = NetEvent::Input {
        server_frame: 0,
        origin_frame: 0,
        target_frame: 2,
        input: PlayerInput::new(PlayerId::HOST, PlayerCommand::Noop),
    };
    assert_eq!(lane_of_event(&input), Tier1Lane::Gameplay);
    assert_eq!(
        lane_of_event(&NetEvent::BeginSim {
            frame: 1,
            start_epoch_ms: 0,
        }),
        Tier1Lane::Control
    );
    assert_eq!(
        lane_of_event(&NetEvent::InitialSnapshot {
            frame: 1,
            engine_bytes: vec![1],
            assets_digest: [0; 32],
        }),
        Tier1Lane::Control
    );
    assert_eq!(
        lane_of_event(&NetEvent::PeerStateHash(StateHashReport {
            frame: 25,
            hash: Some(1),
            clock_frame: None,
            ms_until_next_frame: None,
        })),
        Tier1Lane::Advisory
    );
    assert_eq!(
        lane_of_outbound(&NetOutbound::Input {
            origin_frame: 3,
            command: PlayerCommand::Noop,
        }),
        Tier1Lane::Gameplay
    );
    assert_eq!(
        lane_of_outbound(&NetOutbound::ReadyToSim { frame: 0 }),
        Tier1Lane::Control
    );
    assert_eq!(
        lane_of_outbound(&NetOutbound::Chat { text: "x".into() }),
        Tier1Lane::Advisory
    );
    assert_eq!(
        lane_of_outbound(&NetOutbound::ReconnectForSnapshot {
            player_id: PlayerId(1),
            reason: "test".into(),
        }),
        Tier1Lane::Control
    );
}

/// The control-lane clamp invariant, at maximum hostile settings: even with
/// 100% drop/dup configured, control items are delivered exactly once, in
/// capture order — snapshot before the BeginSim that follows it. Gameplay
/// inbound is never silently dropped; advisory may vanish entirely.
#[test]
fn soak_tier1_control_lane_fifo_clamp_never_reorders_or_drops() {
    for seed in 0..16u64 {
        let config = Tier1FaultConfig {
            delay_msgs: 8,
            drop_pct: 1.0,
            dup_pct: 1.0,
            reorder_window: 8,
        };
        let (mut proxy, transport_in_tx, _transport_out_rx, game_in_rx, _game_out_tx) =
            Tier1Proxy::new(config, seed, 1);
        let mut control_capture: Vec<String> = Vec::new();
        let mut gameplay_capture: Vec<String> = Vec::new();
        for i in 0..10u32 {
            let snapshot = NetEvent::InitialSnapshot {
                frame: i,
                engine_bytes: vec![i as u8],
                assets_digest: [0; 32],
            };
            let begin = NetEvent::BeginSim {
                frame: i,
                start_epoch_ms: u64::from(i),
            };
            let gameplay = NetEvent::Input {
                server_frame: 0,
                origin_frame: i,
                target_frame: i + 2,
                input: PlayerInput::new(PlayerId(1), PlayerCommand::SetLockAlt(i % 2 == 0)),
            };
            let advisory = NetEvent::Note(format!("note-{i}"));
            for event in [snapshot, gameplay, advisory, begin] {
                match &event {
                    NetEvent::InitialSnapshot { .. } | NetEvent::BeginSim { .. } => {
                        control_capture.push(event_key(&event));
                    }
                    NetEvent::Input { .. } => gameplay_capture.push(event_key(&event)),
                    _ => {}
                }
                transport_in_tx.send(event).unwrap();
            }
        }
        for _ in 0..200 {
            proxy.pump();
        }
        let delivered: Vec<NetEvent> = game_in_rx.try_iter().collect();
        let delivered_control: Vec<String> = delivered
            .iter()
            .filter(|event| lane_of_event(event) == Tier1Lane::Control)
            .map(event_key)
            .collect();
        assert_eq!(
            delivered_control, control_capture,
            "seed {seed}: control lane must deliver in exact capture order"
        );
        // Snapshot-before-BeginSim, the ordering the game-layer admission
        // Fatal guards, holds for every pair under maximal delay draws.
        for i in 0..10u32 {
            let snapshot_at = delivered_control
                .iter()
                .position(|key| key.starts_with("InitialSnapshot|"))
                .expect("snapshot delivered");
            let begin_at = delivered_control
                .iter()
                .position(|key| key.starts_with("BeginSim|"))
                .expect("begin delivered");
            assert!(snapshot_at < begin_at, "seed {seed} pair {i}");
            break;
        }
        let delivered_gameplay: Vec<String> = delivered
            .iter()
            .filter(|event| lane_of_event(event) == Tier1Lane::Gameplay)
            .map(event_key)
            .collect();
        assert!(
            proxy
                .inbound_captures
                .iter()
                .filter(|c| c.lane == Tier1Lane::Gameplay)
                .all(|c| !c.dropped),
            "seed {seed}: inbound gameplay must never be silently dropped"
        );
        let mut sorted_delivered = delivered_gameplay.clone();
        sorted_delivered.sort();
        let mut sorted_expected: Vec<String> = gameplay_capture
            .iter()
            .flat_map(|key| [key.clone(), key.clone()])
            .collect();
        sorted_expected.sort();
        assert_eq!(
            sorted_delivered, sorted_expected,
            "seed {seed}: dup_pct=1.0 delivers each gameplay item exactly twice"
        );
        assert!(
            delivered
                .iter()
                .all(|event| !matches!(event, NetEvent::Note(_))),
            "seed {seed}: advisory at drop_pct=1.0 delivers nothing"
        );
    }
}

/// Same seed + same feed => identical delivery; and gameplay reorder inside
/// the window really occurs for some seed (the fault is modeled, and the
/// sorted multiset still matches capture).
#[test]
fn soak_tier1_proxy_is_seeded_reproducible_and_reorders_gameplay() {
    fn run(seed: u64) -> Vec<String> {
        let config = Tier1FaultConfig {
            delay_msgs: 0,
            drop_pct: 0.0,
            dup_pct: 0.0,
            reorder_window: 4,
        };
        let (mut proxy, transport_in_tx, _transport_out_rx, game_in_rx, _game_out_tx) =
            Tier1Proxy::new(config, seed, 1);
        for i in 0..16u32 {
            transport_in_tx
                .send(NetEvent::Input {
                    server_frame: 0,
                    origin_frame: i,
                    target_frame: i + 2,
                    input: PlayerInput::new(PlayerId(1), PlayerCommand::Noop),
                })
                .unwrap();
        }
        for _ in 0..64 {
            proxy.pump();
        }
        game_in_rx
            .try_iter()
            .map(|event| event_key(&event))
            .collect()
    }
    assert_eq!(run(9), run(9), "seeded proxy must reproduce exactly");
    let mut saw_reorder = false;
    for seed in 1..32u64 {
        let delivered = run(seed);
        let mut sorted = delivered.clone();
        sorted.sort();
        assert_eq!(sorted.len(), 16, "seed {seed}");
        let capture_order: Vec<String> = (0..16u32)
            .map(|i| format!("Input|0|{i}|{}|1|Noop", i + 2))
            .collect();
        if delivered != capture_order {
            saw_reorder = true;
        }
        assert_eq!(sorted, {
            let mut expected = capture_order;
            expected.sort();
            expected
        });
    }
    assert!(saw_reorder, "gameplay delay must reorder for some seed");
}

// ─── Tier-1 matrix over real iroh ─────────────────────────────────

#[derive(Default, Debug)]
struct Tier1Report {
    canonical_inputs: usize,
    outbound_dropped_gameplay: usize,
    outbound_duplicated_gameplay: usize,
    inbound_duplicated_gameplay: usize,
    advisory_dropped: usize,
    chat_deliveries: usize,
}

fn run_tier1_matrix_seed(seed: u64) -> Tier1Report {
    let config = Tier1FaultConfig::for_seed(seed);
    let mut session = Tier1Session::start_leaked(seed, config, 3, TIER1_SNAPSHOT_FRAME);
    session.add_client("alice1", 1);
    session.add_client("alice2", 2);
    session.begin_all(TIER1_SNAPSHOT_FRAME);

    // Snapshot + BeginSim expectations, including identical barrier epoch.
    let mut begin_epoch: Option<u64> = None;
    for (idx, peer) in session.peers.iter().enumerate() {
        let begins: Vec<u64> = peer
            .log
            .iter()
            .filter_map(|event| match event {
                NetEvent::BeginSim {
                    frame,
                    start_epoch_ms,
                } if *frame == TIER1_SNAPSHOT_FRAME => Some(*start_epoch_ms),
                _ => None,
            })
            .collect();
        assert_eq!(begins.len(), 1, "seed {seed} peer {idx} BeginSim count");
        match begin_epoch {
            None => begin_epoch = Some(begins[0]),
            Some(epoch) => assert_eq!(epoch, begins[0], "seed {seed} peer {idx} epoch"),
        }
        if idx > 0 {
            let snapshot_at = peer
                .log
                .iter()
                .position(|event| matches!(event, NetEvent::InitialSnapshot { .. }))
                .expect("client snapshot");
            let begin_at = peer
                .log
                .iter()
                .position(|event| matches!(event, NetEvent::BeginSim { .. }))
                .expect("client begin");
            assert!(
                snapshot_at < begin_at,
                "seed {seed} peer {idx}: snapshot must precede BeginSim in delivered order"
            );
            assert_eq!(
                peer.log
                    .iter()
                    .filter(|event| matches!(event, NetEvent::InitialSnapshot { .. }))
                    .count(),
                1,
                "seed {seed} peer {idx}: exactly one initial snapshot"
            );
        }
        // Delivered control order == captured control order (FIFO clamp),
        // at this peer's channel end, under this seed's delays.
        let delivered_control: Vec<String> = peer
            .log
            .iter()
            .filter(|event| lane_of_event(event) == Tier1Lane::Control)
            .map(event_key)
            .collect();
        let captured_control: Vec<String> = peer
            .proxy
            .inbound_captures
            .iter()
            .filter(|c| c.lane == Tier1Lane::Control && !c.dropped)
            .map(|c| c.key.clone())
            .collect();
        assert_eq!(
            delivered_control, captured_control,
            "seed {seed} peer {idx}: control delivery reordered or lost an item"
        );
    }

    // Gameplay burst from all three seats. Origin encodes a global attempt
    // sequence; the server frame cursor stays at the snapshot frame, so the
    // production stamp must be exactly bounded_input_target_frame(100, origin)
    // for every broadcast at every peer. One far-future origin exercises the
    // clamp through the real wire when it is not dropped pre-stamp.
    const BURST_PER_SEAT: usize = 12;
    let mut sent_per_peer = vec![0usize; session.peers.len()];
    let mut report = Tier1Report::default();
    for global in 0..(BURST_PER_SEAT * 3) {
        let peer_idx = global % 3;
        let per_seat = (global / 3) as u32;
        let command = match per_seat % 4 {
            0 => PlayerCommand::SetLockAlt(per_seat % 8 < 4),
            1 => PlayerCommand::CrouchDown,
            2 => PlayerCommand::StandUp,
            _ => PlayerCommand::AssignQuickGroup {
                index: u8::try_from(per_seat % 4).unwrap(),
            },
        };
        session.send(
            peer_idx,
            NetOutbound::Input {
                origin_frame: TIER1_SNAPSHOT_FRAME + global as u32,
                command,
            },
        );
        sent_per_peer[peer_idx] += 1;
    }
    session.send(
        1,
        NetOutbound::Input {
            origin_frame: TIER1_SNAPSHOT_FRAME + 10_000,
            command: PlayerCommand::SetLockAlt(true),
        },
    );
    sent_per_peer[1] += 1;
    for idx in 0..session.peers.len() {
        session.wait_outbound_gameplay_captured(idx, sent_per_peer[idx]);
    }
    let connect_seat_inputs = session.peers.len() - 1;
    let expected_server_inputs = connect_seat_inputs
        + session
            .peers
            .iter()
            .map(|peer| peer.proxy.outbound_surviving_gameplay_count())
            .sum::<usize>();
    report.canonical_inputs = expected_server_inputs;
    report.outbound_dropped_gameplay = session
        .peers
        .iter()
        .map(|peer| {
            peer.proxy
                .outbound_captures
                .iter()
                .filter(|c| c.lane == Tier1Lane::Gameplay && c.dropped)
                .count()
        })
        .sum();
    report.outbound_duplicated_gameplay = session
        .peers
        .iter()
        .map(|peer| {
            peer.proxy
                .outbound_captures
                .iter()
                .filter(|c| c.lane == Tier1Lane::Gameplay && c.duplicate_extra)
                .count()
        })
        .sum();

    // Wait for the exact accounted server stream at every peer.
    {
        let deadline = Instant::now() + TIER1_WAIT;
        loop {
            session.pump_all();
            session.drain_all();
            if session
                .peers
                .iter()
                .all(|peer| normalized_gameplay_count(peer) == expected_server_inputs)
            {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "tier1 seed {seed}: canonical gameplay counts {:?} never reached \
                     accounted {expected_server_inputs} (config={config:?})",
                    session
                        .peers
                        .iter()
                        .map(normalized_gameplay_count)
                        .collect::<Vec<_>>()
                );
            }
            match session.peers[0]
                .game_in_rx
                .recv_timeout(Duration::from_millis(5))
            {
                Ok(event) => session.peers[0].log.push(event),
                Err(_) => {}
            }
        }
    }
    session.settle("gameplay burst");

    // Production stamping, asserted on every delivered copy at every peer.
    for (idx, peer) in session.peers.iter().enumerate() {
        for event in &peer.log {
            if let NetEvent::Input {
                server_frame,
                origin_frame,
                target_frame,
                ..
            } = event
            {
                assert_eq!(
                    *target_frame,
                    bounded_input_target_frame(*server_frame, *origin_frame),
                    "seed {seed} peer {idx}: stamp mismatch server={server_frame} \
                     origin={origin_frame} target={target_frame}"
                );
            }
        }
        assert_no_fatal(&peer.log, seed, &format!("peer {idx}"));
    }

    // Identical ordered broadcast stream at the transport capture point
    // (exact server order, before inbound fault scheduling), and identical
    // canonical stamp order after removing recorded inbound duplicates.
    let host_capture = session.peers[0].proxy.inbound_gameplay_capture_keys();
    let mut host_stamp_order = normalized_gameplay(&session.peers[0]);
    host_stamp_order.sort();
    assert_eq!(
        host_capture.len(),
        expected_server_inputs,
        "seed {seed} capture count"
    );
    for (idx, peer) in session.peers.iter().enumerate().skip(1) {
        assert_eq!(
            peer.proxy.inbound_gameplay_capture_keys(),
            host_capture,
            "seed {seed} peer {idx}: capture-order broadcast streams diverge"
        );
        let mut stamp_order = normalized_gameplay(peer);
        stamp_order.sort();
        assert_eq!(
            stamp_order, host_stamp_order,
            "seed {seed} peer {idx}: canonical stamp-order streams diverge"
        );
    }
    report.inbound_duplicated_gameplay = session
        .peers
        .iter()
        .map(|peer| peer.proxy.inbound_dup_extra_keys(Tier1Lane::Gameplay).len())
        .sum();

    // Per-player sender ledger vs receivers: origins each seat actually
    // submitted (minus pre-stamp drops, plus stamp-out duplicates) are
    // exactly the origins every peer canonically received for that seat.
    // Server-generated ConnectSeat inputs are excluded (no outbound ledger).
    for seat in 0..session.peers.len() {
        let submitted = session.peers[seat]
            .proxy
            .outbound_surviving_gameplay_origins();
        for (idx, peer) in session.peers.iter().enumerate() {
            let mut received: Vec<u32> = normalized_gameplay(peer)
                .iter()
                .filter(|tuple| tuple.3 == seat as u8 && !tuple.4.starts_with("ConnectSeat"))
                .map(|tuple| tuple.1)
                .collect();
            received.sort_unstable();
            assert_eq!(
                received, submitted,
                "seed {seed}: seat {seat} origins at peer {idx} disagree with sender ledger"
            );
        }
    }

    // Advisory traffic: state hashes (host -> clients) and one chat per
    // seat. Integrity is exact; delivery itself is fault-lossy by design.
    let hash_report = StateHashReport {
        frame: 125,
        hash: Some(0x71E1_0000 + seed as u64),
        clock_frame: Some(125),
        ms_until_next_frame: Some(16),
    };
    for _ in 0..4 {
        session.send(0, NetOutbound::StateHash(hash_report.clone()));
    }
    let mut expected_notes: Vec<String> = Vec::new();
    for (idx, nickname) in ["host", "alice1", "alice2"].iter().enumerate() {
        let text = format!("tier1-chat-{seed}-{nickname}");
        expected_notes.push(format!("{nickname}: {text}"));
        session.send(idx, NetOutbound::Chat { text });
        session.pump_all();
    }
    // Wait on actual deliveries, not proxy quiet rounds: under parallel
    // test load an advisory frame can still be in flight between the
    // server broadcast and a client proxy capture while every proxy queue
    // is momentarily empty, and a quiet-rounds settle would return early.
    {
        let deadline = Instant::now() + TIER1_WAIT;
        loop {
            session.pump_all();
            session.drain_all();
            let hashes = session
                .peers
                .iter()
                .map(|peer| {
                    peer.log
                        .iter()
                        .filter(|event| matches!(event, NetEvent::PeerStateHash(_)))
                        .count()
                })
                .sum::<usize>();
            let notes = session
                .peers
                .iter()
                .map(|peer| {
                    peer.log
                        .iter()
                        .filter(|event| {
                            matches!(event, NetEvent::Note(text) if text.contains("tier1-chat-"))
                        })
                        .count()
                })
                .sum::<usize>();
            if hashes >= 1 && notes >= 1 {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "tier1 seed {seed}: advisory deliveries never arrived \
                     (hashes={hashes} notes={notes}) within {TIER1_WAIT:?}"
                );
            }
            match session.peers[0]
                .game_in_rx
                .recv_timeout(Duration::from_millis(5))
            {
                Ok(event) => session.peers[0].log.push(event),
                Err(_) => {}
            }
        }
    }
    session.settle("advisory");
    let mut hash_deliveries = 0usize;
    let mut note_deliveries = 0usize;
    report.advisory_dropped = session
        .peers
        .iter()
        .map(|peer| {
            peer.proxy
                .inbound_captures
                .iter()
                .filter(|c| c.lane == Tier1Lane::Advisory && c.dropped)
                .count()
                + peer
                    .proxy
                    .outbound_captures
                    .iter()
                    .filter(|c| c.lane == Tier1Lane::Advisory && c.dropped)
                    .count()
        })
        .sum();
    for peer in &session.peers {
        for event in &peer.log {
            if let NetEvent::PeerStateHash(report_received) = event {
                assert_eq!(*report_received, hash_report, "seed {seed}: hash corrupted");
                hash_deliveries += 1;
            }
            if let NetEvent::Note(text) = event
                && text.contains("tier1-chat-")
            {
                assert!(
                    expected_notes.contains(text),
                    "seed {seed}: invented chat note {text:?}"
                );
                note_deliveries += 1;
            }
        }
    }
    assert!(hash_deliveries >= 1, "seed {seed}: no state hash survived");
    assert!(note_deliveries >= 1, "seed {seed}: no chat note survived");
    report.chat_deliveries = note_deliveries;
    for (idx, peer) in session.peers.iter().enumerate() {
        assert_no_fatal(&peer.log, seed, &format!("peer {idx} after advisory"));
    }

    session.shutdown();
    report
}

#[test]
fn soak_tier1_fault_matrix_seeds_0_to_7() {
    for seed in 0..8u64 {
        let started = Instant::now();
        let config = Tier1FaultConfig::for_seed(seed);
        eprintln!("tier1 soak seed {seed}: config={config:?}");
        let report = run_tier1_matrix_seed(seed);
        eprintln!(
            "tier1 soak seed {seed}: {:?} config={config:?} canonical={} \
             out_dropped={} out_dup={} in_dup={} advisory_dropped={} chats={}",
            started.elapsed(),
            report.canonical_inputs,
            report.outbound_dropped_gameplay,
            report.outbound_duplicated_gameplay,
            report.inbound_duplicated_gameplay,
            report.advisory_dropped,
            report.chat_deliveries,
        );
        assert!(report.canonical_inputs >= 2, "seed {seed}: stream vanished");
    }
}

// ─── Late input beyond the horizon: snapshot reconnect ────────────

const LATE_INPUT_SEED: u64 = 4242;

/// Drive the sealed late-input scenario through the client session's
/// snapshot rejoin and hand the live session back: `(session, marker,
/// issued reason)`, where `marker` is the client log length just before
/// the host issued the reconnect. Shared by the green recovery test and
/// the ignored reason-delivery repro below.
fn run_tier1_late_input_scenario() -> (Tier1Session, usize, String) {
    let seed = LATE_INPUT_SEED;
    let config = Tier1FaultConfig {
        delay_msgs: 2,
        drop_pct: 0.0,
        dup_pct: 0.0,
        reorder_window: 2,
    };
    let mut session = Tier1Session::start_leaked(seed, config, 2, TIER1_SNAPSHOT_FRAME);
    session.add_client("alice1", 1);
    session.begin_all(TIER1_SNAPSHOT_FRAME);

    // A normal input flows and is stamped at the snapshot frame cursor.
    session.send(
        1,
        NetOutbound::Input {
            origin_frame: TIER1_SNAPSHOT_FRAME,
            command: PlayerCommand::CrouchDown,
        },
    );
    session.wait_for(0, "normal input at host", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { server_frame: 100, origin_frame: 100, target_frame: 102, input }
                    if input.player_id.0 == 1
            )
        })
    });

    // The host frame advances far beyond the next input's stamp while that
    // input sits awaiting drain: at drain time its target is below the
    // (test-modeled) rollback horizon. The production timeline would refuse
    // the splice and request exactly this reconnect; assert the transport
    // half: server drops the seat, the client session drops and re-handshakes
    // from the snapshot, and fresh input flows afterwards.
    session
        .frame_cursor
        .store(20_000, std::sync::atomic::Ordering::Relaxed);
    session.send(
        1,
        NetOutbound::Input {
            origin_frame: TIER1_SNAPSHOT_FRAME,
            command: PlayerCommand::StandUp,
        },
    );
    session.wait_for(0, "late input at host", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { server_frame: 20_000, origin_frame: 100, target_frame: 20_002, input }
                    if input.player_id.0 == 1
                    && matches!(input.command, PlayerCommand::StandUp)
            )
        })
    });
    session
        .frame_cursor
        .store(30_000, std::sync::atomic::Ordering::Relaxed);
    let effective_frame = 30_000u32;
    let late_target = 20_002u32;
    assert!(effective_frame - late_target > TIER1_TEST_ROLLBACK_HORIZON);
    let reason = format!(
        "input for frame {late_target} arrived after rollback horizon {} \
         at local frame {effective_frame}",
        effective_frame - TIER1_TEST_ROLLBACK_HORIZON
    );
    let client_marker = session.peers[1].log.len();
    session.send(
        0,
        NetOutbound::ReconnectForSnapshot {
            player_id: PlayerId(1),
            reason: reason.clone(),
        },
    );
    session.wait_for(1, "snapshot reconnect after late input", move |log| {
        log.iter()
            .skip(client_marker)
            .any(|event| matches!(event, NetEvent::Disconnected))
            && log
                .iter()
                .skip(client_marker)
                .any(|event| matches!(event, NetEvent::Reconnected))
            && log
                .iter()
                .skip(client_marker)
                .filter(|event| matches!(event, NetEvent::AssignedLocalSeat(seat) if seat.0 == 1))
                .count()
                >= 1
            && log
                .iter()
                .skip(client_marker)
                .filter(|event| matches!(event, NetEvent::InitialSnapshot { .. }))
                .count()
                >= 1
            && log
                .iter()
                .skip(client_marker)
                .filter(|event| matches!(event, NetEvent::BeginSim { .. }))
                .count()
                >= 1
    });
    // The production client game loop answers a re-adopted snapshot with
    // ReadyToSim; without it the server's gameplay gate (host frame plus
    // peer ready frame) correctly ignores this seat's next input. Settle
    // so the ready frame is on the wire before any post-reconnect input:
    // both ride the one QUIC stream, so server processing order follows.
    session.send(
        1,
        NetOutbound::ReadyToSim {
            frame: TIER1_SNAPSHOT_FRAME,
        },
    );
    session.settle("post-reconnect ready");
    (session, client_marker, reason)
}

#[test]
fn soak_tier1_late_input_beyond_horizon_reconnects_from_snapshot() {
    let seed = LATE_INPUT_SEED;
    let (mut session, client_marker, _reason) = run_tier1_late_input_scenario();
    {
        let log = &session.peers[1].log;
        let disconnected = first_index_where(log, client_marker, |event| {
            matches!(event, NetEvent::Disconnected)
        })
        .expect("disconnect published");
        let reconnected = first_index_where(log, disconnected, |event| {
            matches!(event, NetEvent::Reconnected)
        })
        .expect("reconnected published");
        let snapshot = first_index_where(log, reconnected, |event| {
            matches!(event, NetEvent::InitialSnapshot { frame: 100, .. })
        })
        .expect("snapshot after reconnect");
        let begin = first_index_where(log, snapshot, |event| {
            matches!(event, NetEvent::BeginSim { frame: 100, .. })
        })
        .expect("begin after snapshot");
        assert!(disconnected < reconnected && reconnected < snapshot && snapshot < begin);
        // The seat is the same authenticated seat, reclaimed — never a
        // silent continuation on the stale prediction future. The issued
        // reason *text* is asserted by the reason-delivery test below.
    }
    assert_no_fatal(&session.peers[0].log, seed, "host");
    assert_no_fatal(&session.peers[1].log, seed, "client");

    // Fresh input after the snapshot rejoin flows with a fresh stamp.
    session.send(
        1,
        NetOutbound::Input {
            origin_frame: 30_000,
            command: PlayerCommand::SetLockAlt(true),
        },
    );
    session.wait_for(0, "post-reconnect input at host", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { server_frame: 30_000, origin_frame: 30_000, target_frame: 30_002, input }
                    if input.player_id.0 == 1
            )
        })
    });
    session.settle("late-input reconnect");
    assert_no_fatal(&session.peers[0].log, seed, "host final");
    assert_no_fatal(&session.peers[1].log, seed, "client final");
    session.shutdown();
}

/// Reason delivery (seed 4242): `drop_peer_for_snapshot` queues
/// `ReconnectRequired { reason }` intending the peer to learn *why* it must
/// reconnect. Writing the frame only buffers it in the server's QUIC stack,
/// so closing the connection as soon as the writer queue drains loses the
/// race on the real wire: the client session ended with a generic
/// "read frame header: connection lost" drop note instead of the issued
/// rollback-horizon reason (repro observed deterministically before the
/// drain-before-close fix in `handle_incoming_peer`). Recovery was always
/// unaffected — the close itself drives the same snapshot rejoin the green
/// test above asserts — so this pins the diagnostic/terminal frame, not a
/// desync.
#[test]
fn soak_tier1_repro_reconnect_required_reason_lost_before_close() {
    let (mut session, client_marker, reason) = run_tier1_late_input_scenario();
    let notes: Vec<String> = session.peers[1]
        .log
        .iter()
        .skip(client_marker)
        .filter_map(|event| match event {
            NetEvent::Note(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let reason_delivered = notes.iter().any(|note| note.contains(&reason));
    session.shutdown();
    assert!(
        reason_delivered,
        "expected the issued reconnect reason {reason:?} in client notes, got {notes:?}"
    );
}

/// The drain boundary behind the repro above, pinned without a wire peer:
/// a peer that closes promptly releases the wait immediately, and a peer
/// that never closes (never consumed the terminal frame) is released by
/// the deadline so `handle_incoming_peer` still closes it — the same
/// semantics as `commit_drain_deadline_releases_a_peer_that_never_writes`.
#[tokio::test]
async fn soak_tier1_terminal_frame_drain_deadline_releases_a_peer_that_never_closes() {
    let released = tokio::time::timeout(
        Duration::from_secs(1),
        await_peer_close_before_close(std::future::pending(), Duration::from_millis(10)),
    )
    .await
    .expect("bounded drain released at its deadline, not indefinitely");
    assert!(
        !released,
        "a peer that never closes reports the deadline path"
    );

    let released = tokio::time::timeout(
        Duration::from_secs(1),
        await_peer_close_before_close(
            std::future::ready(iroh::endpoint::ConnectionError::LocallyClosed),
            Duration::from_secs(30),
        ),
    )
    .await
    .expect("a peer close releases the drain immediately");
    assert!(released, "a peer close reports the drained path");
}

// ─── Host shutdown + relaunch with the same key ───────────────────

#[test]
fn soak_tier1_host_relaunch_same_key_reclaims_seat() {
    let seed = 777u64;
    let config = Tier1FaultConfig::ZERO;
    let campaign = MultiplayerCampaignSession::default();
    let host_key = iroh::SecretKey::generate();
    let client_key = iroh::SecretKey::generate();

    fn generation(
        campaign: &MultiplayerCampaignSession,
        host_key: iroh::SecretKey,
        seed: u64,
        config: Tier1FaultConfig,
        attempt_deadline: Duration,
    ) -> Tier1Session {
        let snapshot_bytes =
            format!("tier1-snapshot-seed-{seed}-frame-{TIER1_SNAPSHOT_FRAME}").into_bytes();
        let deadline = Instant::now() + attempt_deadline;
        loop {
            let snapshot_slot = Arc::new(StdMutex::new(Some((
                TIER1_SNAPSHOT_FRAME,
                snapshot_bytes.clone(),
            ))));
            let frame_cursor = Arc::new(AtomicU32::new(TIER1_SNAPSHOT_FRAME));
            let (proxy, transport_in_tx, transport_out_rx, game_in_rx, game_out_tx) =
                Tier1Proxy::new(config, seed, 0);
            let result = start_server_inner(
                campaign,
                host_key.clone(),
                ServerConfig {
                    host_nickname: "host".into(),
                    mission_id: "Dem_Lei_MP".into(),
                    mission_seed: 700 + seed,
                    sim_config: robin_engine::engine::SimConfig::default(),
                    speech_timing_locale: None,
                    expected_players: 2,
                    browser_join_enabled: false,
                },
                ServerChannels {
                    incoming_tx: transport_in_tx,
                    outgoing_rx: transport_out_rx,
                    frame_cursor: Arc::clone(&frame_cursor),
                    initial_snapshot: Arc::clone(&snapshot_slot),
                    assets_digest: Arc::new(StdMutex::new(Some([0; 32]))),
                    initial_snapshot_signal: Default::default(),
                    session_seats: Default::default(),
                },
                None,
            );
            match result {
                Ok(server) => {
                    return Tier1Session::from_parts(
                        server,
                        peer_from_proxy(proxy, game_in_rx, game_out_tx),
                        frame_cursor,
                        snapshot_slot,
                        snapshot_bytes,
                        seed,
                        config,
                    );
                }
                Err(error) => {
                    // The previous generation's campaign lease/context can
                    // still be draining on its peer tasks; bound-retry with
                    // a fresh channel bundle, existing-test polling style.
                    assert!(
                        Instant::now() < deadline,
                        "relaunch start never acquired the campaign: {error}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    let mut first = generation(
        &campaign,
        host_key.clone(),
        seed,
        config,
        Duration::from_secs(5),
    );
    let frozen_addr = first.server.connect_string();
    let endpoint_id = first.server.endpoint_id();
    first.add_client_with_key(client_key.clone(), "alice1", 1);
    first.begin_all(TIER1_SNAPSHOT_FRAME);
    first.send(
        1,
        NetOutbound::Input {
            origin_frame: TIER1_SNAPSHOT_FRAME,
            command: PlayerCommand::CrouchDown,
        },
    );
    first.wait_for(0, "pre-shutdown input", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { target_frame: 102, input, .. }
                    if input.player_id.0 == 1
            )
        })
    });

    // Host shutdown while the client is live: the client session ends with
    // the documented host-left Fatal (existing transport-test expectation).
    first.server.shutdown();
    first.wait_for(1, "host-left fatal", |log| {
        log.iter().any(|event| {
            matches!(event, NetEvent::Fatal(fatal) if fatal.to_string().contains("The host has left the game."))
        })
    });
    for client in &mut first.clients {
        client.shutdown();
    }
    drop(first);

    // Relaunch on the same campaign + same host key: the campaign endpoint
    // and frozen address survive, and the same client key reclaims seat 1
    // and adopts the snapshot.
    let mut second = generation(&campaign, host_key, seed, config, Duration::from_secs(15));
    assert_eq!(second.server.endpoint_id(), endpoint_id);
    assert_eq!(second.server.connect_string(), frozen_addr);
    second.add_client_with_key(client_key, "alice1", 1);
    second.begin_all(TIER1_SNAPSHOT_FRAME);
    second.send(
        1,
        NetOutbound::Input {
            origin_frame: TIER1_SNAPSHOT_FRAME,
            command: PlayerCommand::StandUp,
        },
    );
    second.wait_for(0, "post-relaunch input at host", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { server_frame: 100, origin_frame: 100, target_frame: 102, input }
                    if input.player_id.0 == 1
                    && matches!(input.command, PlayerCommand::StandUp)
            )
        })
    });
    second.wait_for(1, "post-relaunch input at client", |log| {
        log.iter().any(|event| {
            matches!(
                event,
                NetEvent::Input { target_frame: 102, input, .. }
                    if input.player_id.0 == 1
                    && matches!(input.command, PlayerCommand::StandUp)
            )
        })
    });
    for event in &second.peers[1].log {
        assert!(
            !matches!(event, NetEvent::Fatal(_)),
            "relaunched client must not carry a fatal: {event:?}"
        );
    }
    second.shutdown();
}
