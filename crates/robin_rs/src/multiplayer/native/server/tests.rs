//! Native server transport tests: peer dispatch, transition trackers, seat
//! ownership, and real-iroh host sessions.
use super::{
    HostSessionContinuation, PeerOwner, PendingSnapshotTransition, SeatClaimKind, ServerPeers,
    connect_client_with_key, retain_transition_peer_for_reconnect, start_server_with_key,
    take_committed_snapshot_transition, validate_peer_command_authority,
    validate_server_gameplay_outbound, validate_server_gameplay_wire_msg,
};
use crate::multiplayer::{ServerChannels, ServerConfig};
use robin_engine::multiplayer::{InitialSnapshotData, NetEvent, NetMsg, NetOutbound};
use robin_engine::player_command::PlayerId;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::{Receiver, channel, sync_channel};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::unbounded_channel;

// No socket/runtime is needed: tests drive the exact synchronous dispatcher
// called by run_server_peer_reader after bounded frame decoding.
fn writer_pair() -> (
    tokio::sync::mpsc::Sender<super::super::peer_limits::QueuedFrame>,
    tokio::sync::mpsc::Receiver<super::super::peer_limits::QueuedFrame>,
) {
    tokio::sync::mpsc::channel(super::super::peer_limits::PEER_WRITER_QUEUE_FRAMES)
}

fn event_channel() -> (
    robin_engine::multiplayer::NetEventSender,
    Receiver<NetEvent>,
) {
    event_channel_with_capacity(robin_engine::multiplayer::MAX_INCOMING_EVENTS)
}

fn event_channel_with_capacity(
    capacity: usize,
) -> (
    robin_engine::multiplayer::NetEventSender,
    Receiver<NetEvent>,
) {
    let (tx, rx) = sync_channel(capacity);
    (robin_engine::multiplayer::NetEventSender::new(tx), rx)
}

fn dispatch_test_context() -> (super::ServerContext, Receiver<NetEvent>) {
    dispatch_test_context_with_incoming(robin_engine::multiplayer::MAX_INCOMING_EVENTS)
}

fn dispatch_test_context_with_incoming(
    incoming_capacity: usize,
) -> (super::ServerContext, Receiver<NetEvent>) {
    let campaign = super::MultiplayerCampaignSession::default();
    let (incoming_tx, incoming_rx) = event_channel_with_capacity(incoming_capacity);
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let context = super::ServerContext {
        host_left: super::AtomicBool::new(false),
        connections: super::Mutex::new(std::collections::HashMap::new()),
        commit_drain: super::Mutex::new(None),
        peer_tasks: Arc::new(tokio::sync::Semaphore::new(
            super::super::peer_limits::MAX_CONCURRENT_PEER_TASKS,
        )),
        campaign: Arc::clone(campaign.state()),
        session_dispatch: super::Mutex::new(()),
        peers: super::Mutex::new(ServerPeers::new(2)),
        incoming_tx,
        host_nickname: "host".into(),
        mission_id: "Dem_Lei_MP".into(),
        mission_seed: 7,
        sim_config: Default::default(),
        host_endpoint_id: iroh::SecretKey::from_bytes(&[9; 32]).public(),
        session_id: super::MultiplayerSessionId([4; 32]),
        continued_session: false,
        relay_url: super::Mutex::new(None),
        speech_timing_locale: None,
        frame_cursor: Arc::new(AtomicU32::new(10)),
        initial_snapshot: Arc::new(StdMutex::new(None)),
        session_seats: Default::default(),
        content: None,
        cancellation: Arc::new(super::AtomicBool::new(false)),
        shutdown_tx,
        started: Instant::now(),
    };
    (context, incoming_rx)
}

#[test]
fn multiplayer_relay_preserves_each_players_order_for_every_peer() {
    use super::{NetMsg, PlayerCommand};

    for players in 2..=robin_engine::coop::MAX_PLAYERS as u8 {
        let (context, events) = dispatch_test_context();
        *context.peers.lock() = ServerPeers::new(u32::from(players));
        let mut claims = Vec::new();
        let mut receivers = Vec::new();
        for peer in 1..players {
            let (sender, receiver) = writer_pair();
            let mut peers = context.peers.lock();
            let claim = peers
                .sessions
                .claim_seat(PeerOwner::Native([peer; 32]), "peer", sender)
                .unwrap();
            peers.readiness.host_frame = Some(10);
            peers.sessions.record_snapshot_sent(claim.seat, 10);
            peers
                .sessions
                .record_ready(claim.seat, claim.generation, 10, Some(10))
                .unwrap();
            claims.push(claim);
            receivers.push(receiver);
        }
        // Different player streams interleave, while each player's two
        // commands must survive the host relay in their original order.
        for value in [false, true] {
            for claim in claims.iter().rev() {
                super::dispatch_server_peer_message(
                    &context,
                    PlayerId(claim.seat),
                    claim.generation,
                    NetMsg::Input {
                        origin_frame: 10,
                        command: PlayerCommand::SetLockAlt(value),
                    },
                    0,
                )
                .unwrap();
            }
        }
        let host_inputs: Vec<_> = events
            .try_iter()
            .map(|event| {
                let NetEvent::Input {
                    target_frame,
                    input,
                    ..
                } = event
                else {
                    panic!("expected input")
                };
                (target_frame, input)
            })
            .collect();
        assert_eq!(host_inputs.len(), 2 * usize::from(players - 1));
        for receiver in &mut receivers {
            let mut forwarded = Vec::new();
            while let Ok(frame) = receiver.try_recv() {
                let NetEvent::Input {
                    target_frame,
                    input,
                    ..
                } = crate::multiplayer::client_gameplay::decode(frame.msg).unwrap()
                else {
                    panic!("expected forwarded input")
                };
                forwarded.push((target_frame, input));
            }
            assert_eq!(
                serde_json::to_value(&forwarded).unwrap(),
                serde_json::to_value(&host_inputs).unwrap()
            );
            for claim in &claims {
                let values: Vec<_> = forwarded
                    .iter()
                    .filter(|(_, input)| input.player_id == PlayerId(claim.seat))
                    .map(|(_, input)| match input.command {
                        PlayerCommand::SetLockAlt(value) => value,
                        _ => panic!("expected toggle"),
                    })
                    .collect();
                assert_eq!(values, [false, true]);
            }
        }
    }
}

#[test]
fn fatal_server_failure_cancels_and_notifies_once() {
    let (context, events) = dispatch_test_context();
    let shutdown = context.shutdown_tx.subscribe();
    super::fail_server(
        &context,
        super::MultiplayerError::LocalState("first failure".into()),
    );
    super::fail_server(
        &context,
        super::MultiplayerError::LocalState("later failure".into()),
    );
    assert!(context.cancellation.load(super::Ordering::Acquire));
    assert!(*shutdown.borrow());
    assert!(
        matches!(events.try_recv(), Ok(NetEvent::Fatal(message)) if message.to_string() == "first failure")
    );
    assert!(matches!(
        events.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn stale_peer_dispatch_rejects_every_effect_before_touching_successor_state() {
    use robin_engine::multiplayer::{
        ModalInstanceId, NetMsg, SnapshotTransitionId, SnapshotTransitionPayload,
    };
    use robin_engine::player_command::{DialogResult, ModalKind};
    for invalidation in ["replacement", "detachment", "release"] {
        let (context, events) = dispatch_test_context();
        let owner = PeerOwner::Native([1; 32]);
        let (sender, mut old_wire) = writer_pair();
        let first = context
            .peers
            .lock()
            .sessions
            .claim_seat(owner, "first", sender)
            .unwrap();
        let (replacement_sender, mut replacement_wire) = writer_pair();
        {
            let mut peers = context.peers.lock();
            match invalidation {
                "replacement" => {
                    peers
                        .sessions
                        .claim_seat(owner, "next", replacement_sender)
                        .unwrap();
                }
                "detachment" => {
                    peers.sessions.detach_writer(&first.seat).unwrap();
                }
                "release" => {
                    assert_eq!(
                        peers
                            .sessions
                            .release_seat_if_owner(first.seat, owner, first.generation),
                        Some(false)
                    );
                }
                _ => unreachable!(),
            }
        }
        let id = SnapshotTransitionId {
            session_id: context.session_id,
            sequence: 1,
        };
        context
            .peers
            .lock()
            .transitions
            .begin(PendingSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id: 7,
                    save_bytes: vec![1],
                    state_hash: 0,
                },
                awaiting: HashSet::from([first.seat]),
                answered: HashSet::new(),
                started_ms: 0,
                deadline_ms: u64::MAX,
            });
        let messages = [
            (
                "input",
                NetMsg::Input {
                    origin_frame: 10,
                    command: super::PlayerCommand::Noop,
                },
            ),
            ("ready", NetMsg::ReadyToSim { frame: 99 }),
            ("snapshot ack", NetMsg::SnapshotTransitionReady { id }),
            (
                "modal proposal",
                NetMsg::ModalProposal(robin_engine::multiplayer::ModalProposal {
                    instance: ModalInstanceId {
                        session_id: context.session_id,
                        opened_frame: 10,
                        occurrence: 1,
                    },
                    kind: ModalKind::Dialog { dialog_id: 44 },
                    result: DialogResult::Completed,
                    requested_frame: 10,
                }),
            ),
        ];
        for (label, message) in messages {
            let error = super::dispatch_server_peer_message(
                &context,
                PlayerId(first.seat),
                first.generation,
                message,
                0,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("generation"),
                "{invalidation} {label}: {error}"
            );
            assert!(
                events.try_recv().is_err(),
                "{invalidation} {label} published a host event"
            );
            assert!(
                old_wire.try_recv().is_err(),
                "{invalidation} {label} published to old writer"
            );
            assert!(
                replacement_wire.try_recv().is_err(),
                "{invalidation} {label} published to successor"
            );
            let peers = context.peers.lock();
            assert!(
                peers
                    .transitions
                    .pending()
                    .unwrap()
                    .awaiting
                    .contains(&first.seat)
            );
            assert!(
                peers
                    .sessions
                    .readiness()
                    .all(|(_, _, ready_frame)| ready_frame.is_none())
            );
            assert!(peers.readiness.begun.is_none());
        }
    }
}

#[test]
fn current_peer_dispatch_publishes_input_and_ready_but_old_generation_cannot() {
    let (context, events) = dispatch_test_context();
    let (sender, mut wire) = writer_pair();
    let claim = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer", sender)
            .unwrap();
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(10);
        peers.sessions.record_snapshot_sent(claim.seat, 10);
        claim
    };
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: 10 },
        0,
    )
    .unwrap();
    assert!(matches!(
        events.try_recv().unwrap(),
        NetEvent::BeginSim { frame: 10, .. }
    ));
    assert!(matches!(
        wire.try_recv().unwrap().msg,
        super::NetMsg::BeginSim { frame: 10, .. }
    ));
    assert_eq!(
        context.peers.lock().sessions.ready_frame(claim.seat),
        Some(10)
    );
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::Input {
            origin_frame: 10,
            command: super::PlayerCommand::Noop,
        },
        0,
    )
    .unwrap();
    assert!(
        matches!(events.try_recv().unwrap(), NetEvent::Input { input, .. } if input.player_id == PlayerId(1))
    );
    assert!(matches!(
        wire.try_recv().unwrap().msg,
        super::NetMsg::BroadcastInput { .. }
    ));
}

/// RH-013: a peer's ready frame is never the release frame. A frame the host
/// could not have sent that seat is refused with a named error, the peer's
/// reader ends, and the session continues at the host frame.
#[test]
fn hostile_peer_ready_frame_is_refused_and_the_session_still_begins_at_the_host_frame() {
    let (context, events) = dispatch_test_context();
    let owner = PeerOwner::Native([31; 32]);
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitialSnapshotData {
        frame: 10,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    });
    context.peers.lock().readiness.host_frame = Some(10);
    let (claim, mut wire) = super::prepare_peer_session(&context, owner, "hostile").unwrap();
    assert_eq!(claim.seat, 1);
    let queued = std::iter::from_fn(|| wire.try_recv().ok())
        .map(|frame| frame.msg)
        .collect::<Vec<_>>();
    assert!(
        queued
            .iter()
            .any(|message| matches!(message, NetMsg::InitialSnapshot { frame: 10, .. })),
        "the seat was sent the snapshot: {queued:?}"
    );
    assert!(
        !queued
            .iter()
            .any(|message| matches!(message, NetMsg::BeginSim { .. }))
    );

    let error = super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: u32::MAX },
        0,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("beyond the host frame 10"),
        "{error}"
    );
    {
        let peers = context.peers.lock();
        assert_eq!(peers.sessions.ready_frame(claim.seat), None);
        assert!(peers.readiness.begun.is_none());
    }
    let seen = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, NetEvent::BeginSim { .. })),
        "{seen:?}"
    );
    let queued = std::iter::from_fn(|| wire.try_recv().ok())
        .map(|frame| frame.msg)
        .collect::<Vec<_>>();
    assert!(
        !queued
            .iter()
            .any(|message| matches!(message, NetMsg::BeginSim { .. })),
        "{queued:?}"
    );

    // The reader's teardown releases the seat; the owner reclaims it and is
    // sent the cached snapshot again before it announces the host frame.
    super::release_peer_session(&context, PlayerId(claim.seat), owner, claim.generation);
    let (reclaimed, mut wire) = super::prepare_peer_session(&context, owner, "hostile").unwrap();
    assert_eq!(reclaimed.seat, claim.seat);
    assert_eq!(reclaimed.kind, SeatClaimKind::Reconnect);
    super::dispatch_server_peer_message(
        &context,
        PlayerId(reclaimed.seat),
        reclaimed.generation,
        super::NetMsg::ReadyToSim { frame: 10 },
        0,
    )
    .unwrap();
    let seen = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        seen.iter()
            .any(|event| matches!(event, NetEvent::BeginSim { frame: 10, .. })),
        "{seen:?}"
    );
    let queued = std::iter::from_fn(|| wire.try_recv().ok())
        .map(|frame| frame.msg)
        .collect::<Vec<_>>();
    assert!(
        queued
            .iter()
            .any(|message| matches!(message, NetMsg::BeginSim { frame: 10, .. })),
        "{queued:?}"
    );
    assert_eq!(
        context.peers.lock().readiness.begun.map(|(frame, _)| frame),
        Some(10)
    );
}

#[test]
fn prepared_transition_suppresses_new_and_cached_simulation_barriers() {
    let (context, events) = dispatch_test_context();
    let (sender, mut wire) = writer_pair();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([1; 32]), "peer", sender)
        .unwrap();
    {
        let mut peers = context.peers.lock();
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(10);
        peers.sessions.record_snapshot_sent(claim.seat, 10);
        peers.transitions.begin(PendingSnapshotTransition {
            id: robin_engine::multiplayer::SnapshotTransitionId {
                session_id: context.session_id,
                sequence: 1,
            },
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 7,
                save_bytes: vec![1],
                state_hash: 0,
            },
            awaiting: HashSet::from([claim.seat]),
            answered: HashSet::new(),
            started_ms: 0,
            deadline_ms: u64::MAX,
        });
    }
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: 10 },
        0,
    )
    .unwrap();
    assert!(context.peers.lock().readiness.begun.is_none());
    context.peers.lock().readiness.begun = Some((10, 500));
    super::finish_seat_connections(&context, &[claim.seat]);
    assert!(events.try_recv().is_err());
    assert!(wire.try_recv().is_err());
    assert!(context.peers.lock().transitions.pending().is_some());
}

/// D26: a seat reconnecting after the barrier has begun is sent its cached
/// `BeginSim` by two authorities — `prepare_peer_session`'s opening queue and
/// `connect_all_provisional_seats` -> `finish_seat_connections`. When the
/// frozen initial snapshot shifts the begin frame, both recompute `now + 100`
/// on separate clock reads, so the seat is offered two different epochs for
/// the same frame and the client's exact-epoch admission check rejects the
/// second. One authority must send exactly one cached `BeginSim` with one
/// stable epoch.
#[test]
fn reconnect_queues_exactly_one_cached_begin_with_stable_epoch() {
    let (context, events) = dispatch_test_context();
    let owner = PeerOwner::Native([21; 32]);
    let (old_writer, _old_rx) = writer_pair();
    let first = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(owner, "peer", old_writer)
            .unwrap();
        peers.readiness.host_frame = Some(10);
        claim
    };
    // Park the authenticated owner so the next claim is a reconnect, and cache
    // a begin whose frame (10) differs from the frozen snapshot frame (54).
    {
        let mut peers = context.peers.lock();
        assert!(
            peers
                .sessions
                .release_seat_if_owner(first.seat, owner, first.generation)
                .is_some()
        );
        peers.readiness.begun = Some((10, 500));
    }
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitialSnapshotData {
        frame: 54,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    });

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer").unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::Reconnect);

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|frame| match frame.msg {
            NetMsg::BeginSim {
                frame,
                start_epoch_ms,
            } => Some((frame, start_epoch_ms)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        begins.len(),
        1,
        "a reconnecting seat is sent exactly one cached BeginSim: {begins:?}"
    );
    let (frame, epoch) = begins[0];
    assert_eq!(
        frame, 54,
        "the snapshot-shifted begin frame is authoritative"
    );
    let earliest = before.saturating_add(100);
    let latest = after.saturating_add(100);
    assert!(
        epoch >= earliest && epoch <= latest,
        "the one cached BeginSim carries a single freshly computed epoch {epoch}, \
         expected within [{earliest}, {latest}]"
    );

    let host_begins = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            NetEvent::BeginSim { frame, .. } => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        host_begins.is_empty(),
        "a seat rejoin is not a host generation: the running host must not be sent the \
         replacement's barrier {host_begins:?}"
    );
}

/// H40: the killed guest reclaims its seat mid-mission as an `ActiveReplacement`
/// while the host is already running on its own barrier. The replacement's join
/// barrier is shifted to the frozen snapshot frame and carries a fresh epoch;
/// it belongs to that seat alone. Delivering it to the host would present a
/// second generation to a session that never reset its admission.
#[test]
fn mid_generation_replacement_does_not_rebegin_the_running_host() {
    let (context, events) = dispatch_test_context();
    let owner = PeerOwner::Native([24; 32]);
    let (first_writer, _first_rx) = writer_pair();
    let first = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(owner, "peer", first_writer)
            .unwrap();
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(0);
        claim
    };
    {
        let mut peers = context.peers.lock();
        peers.readiness.begun = Some((0, 500));
    }
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitialSnapshotData {
        frame: 1,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    });

    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer").unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim.seat, first.seat);
    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|frame| match frame.msg {
            NetMsg::BeginSim { frame, .. } => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        begins,
        vec![1],
        "the replacement seat still gets its snapshot-shifted join barrier"
    );
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, NetEvent::BeginSim { .. })),
        "the running host must not receive the replacement's join barrier"
    );
}

/// D26 fix round 1: an `ActiveReplacement` claim replaces the writer of a
/// seat that is still `sim_connected`. `admit_provisional_sessions` skips such
/// a seat, so `finish_seat_connections` cannot send it a begin and the opening
/// path is its only authority; without it the replacement receives `Welcome`
/// + `InitialSnapshot` but no `BeginSim` and cannot leave
///   `PeerWaitingForBegin`. An evicted owner reclaims with the same claim kind
///   but `sim_connected == false`; that case is covered by the next test.
#[test]
fn active_replacement_queues_cached_begin_from_the_opening_path() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([22; 32]);
    let (first_writer, _first_rx) = writer_pair();
    let first = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(owner, "peer", first_writer)
            .unwrap();
        // A live seat: the replacement keeps `sim_connected` and is therefore
        // invisible to `admit_provisional_sessions`.
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(10);
        claim
    };
    {
        let mut peers = context.peers.lock();
        peers.readiness.begun = Some((10, 500));
    }
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitialSnapshotData {
        frame: 54,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    });

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer").unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim.seat, first.seat, "the live seat is replaced in place");
    assert_ne!(
        claim.generation, first.generation,
        "the replacement owns a new stream generation"
    );
    assert!(context.peers.lock().sessions.is_sim_connected(&claim.seat));

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|frame| match frame.msg {
            NetMsg::BeginSim {
                frame,
                start_epoch_ms,
            } => Some((frame, start_epoch_ms)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        begins.len(),
        1,
        "a live-seat replacement is sent exactly one cached BeginSim: {begins:?}"
    );
    let (frame, epoch) = begins[0];
    assert_eq!(
        frame, 54,
        "the snapshot-shifted begin frame is authoritative"
    );
    let earliest = before.saturating_add(100);
    let latest = after.saturating_add(100);
    assert!(
        epoch >= earliest && epoch <= latest,
        "the replacement's one cached BeginSim carries a single freshly computed epoch {epoch}, \
         expected within [{earliest}, {latest}]"
    );
}

/// Final fix wave: eviction keeps the authenticated owner in `seats` with
/// `sim_connected = false`, so reclaiming it is an `ActiveReplacement` claim
/// that `admit_provisional_sessions` does admit. A claim-kind gate therefore
/// lets both the opening path and `finish_seat_connections` send a begin with
/// two independently recomputed epochs — the D26 signature again. The gate
/// must follow `sim_connected`, not the claim kind.
#[test]
fn evicted_owner_reclaim_sends_exactly_one_cached_begin() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([23; 32]);
    let (first_writer, _first_rx) = writer_pair();
    let first = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(owner, "peer", first_writer)
            .unwrap();
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(10);
        claim
    };
    // Eviction drops admission and the writer but keeps the owner in `seats`,
    // so the next claim is `ActiveReplacement` with `sim_connected == false`.
    {
        let mut peers = context.peers.lock();
        assert_eq!(peers.sessions.evict_unready_seats(), vec![first.seat]);
        assert!(!peers.sessions.is_sim_connected(&first.seat));
        assert!(peers.sessions.sender(&first.seat).is_none());
        assert_eq!(peers.sessions.owner_seat(owner), Some(first.seat));
        peers.readiness.begun = Some((10, 500));
    }
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitialSnapshotData {
        frame: 54,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    });

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer").unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim.seat, first.seat);

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|frame| match frame.msg {
            NetMsg::BeginSim {
                frame,
                start_epoch_ms,
            } => Some((frame, start_epoch_ms)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        begins.len(),
        1,
        "an evicted owner reclaiming its seat is sent exactly one cached BeginSim: {begins:?}"
    );
    let (frame, epoch) = begins[0];
    assert_eq!(
        frame, 54,
        "the snapshot-shifted begin frame is authoritative"
    );
    let earliest = before.saturating_add(100);
    let latest = after.saturating_add(100);
    assert!(
        epoch >= earliest && epoch <= latest,
        "the one cached BeginSim carries a single freshly computed epoch {epoch}, \
         expected within [{earliest}, {latest}]"
    );
}

#[test]
fn current_snapshot_ack_commits_once_and_detaches_authority() {
    let (context, events) = dispatch_test_context();
    let (sender, mut wire) = writer_pair();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([1; 32]), "peer", sender)
        .unwrap();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: context.session_id,
        sequence: 1,
    };
    context
        .peers
        .lock()
        .transitions
        .begin(PendingSnapshotTransition {
            id,
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 7,
                save_bytes: vec![1],
                state_hash: 0,
            },
            awaiting: HashSet::from([claim.seat]),
            answered: HashSet::new(),
            started_ms: 0,
            deadline_ms: u64::MAX,
        });
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::SnapshotTransitionReady { id },
        0,
    )
    .unwrap();
    assert!(
        matches!(wire.try_recv().unwrap().msg, super::NetMsg::CommitSnapshotTransition { id: actual } if actual == id)
    );
    assert!(
        matches!(events.try_recv().unwrap(), NetEvent::CommitSnapshotTransition { id: actual } if actual == id)
    );
    let error = super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::SnapshotTransitionReady { id },
        0,
    )
    .unwrap_err();
    assert!(error.to_string().contains("detached writer"));
    assert!(events.try_recv().is_err());
}

#[test]
fn ready_barrier_commits_at_the_host_frame_whatever_peers_announce() {
    use super::server_protocol::{ReadyBarrier, ReadyDecision};
    let mut barrier = ReadyBarrier {
        host_frame: Some(10),
        ..Default::default()
    };
    assert_eq!(
        barrier.candidate(0, 2, [(true, true, Some(25)), (false, true, Some(99))]),
        ReadyDecision::Begin
    );
    assert_eq!(barrier.commit(100), 10);
    assert_eq!(barrier.begun, Some((10, 100)));
}

#[test]
fn ready_barrier_requires_attached_connected_quorum_and_releases_at_the_host_frame() {
    let mut barrier = super::server_protocol::ReadyBarrier {
        host_frame: Some(10),
        ..Default::default()
    };
    use super::server_protocol::ReadyDecision;
    assert_eq!(
        barrier.candidate(0, 2, [(true, false, Some(20))]),
        ReadyDecision::Wait
    );
    assert_eq!(
        barrier.candidate(1, 2, [(true, true, None)]),
        ReadyDecision::Wait
    );
    assert_eq!(
        barrier.candidate(2, 3, [(true, true, Some(20))]),
        ReadyDecision::Wait
    );
    assert_eq!(
        barrier.candidate(3, 2, [(true, true, Some(20)), (false, true, Some(25))]),
        ReadyDecision::Begin
    );
    assert_eq!(
        barrier.peer_ready_ceiling(),
        Some(10),
        "before release the host frame bounds every peer announcement"
    );
    assert_eq!(barrier.commit(100), 10);
    assert_eq!(barrier.begun, Some((10, 100)));
    assert_eq!(
        barrier.peer_ready_ceiling(),
        None,
        "after release the host frame is historical (D26 reconnect)"
    );
    assert_eq!(
        barrier.candidate(4, 2, [(true, true, Some(20))]),
        ReadyDecision::Wait
    );
    barrier.reset();
    assert!(barrier.host_frame.is_none());
    assert!(barrier.begun.is_none());
}

#[test]
fn ready_barrier_expires_after_its_budget_and_extends_once_for_a_joiner() {
    use super::server_protocol::ReadyDecision;
    let mut barrier = super::server_protocol::ReadyBarrier {
        host_frame: Some(10),
        ..Default::default()
    };
    // The host is ready and alone while a second seat is still expected.
    assert_eq!(
        barrier.candidate(1_000, 2, std::iter::empty()),
        ReadyDecision::Wait
    );
    // A peer admits at 61 s: the wait refreshes once on its behalf.
    let joined = [(true, true, None)];
    assert_eq!(
        barrier.candidate(61_000, 2, joined.iter().copied()),
        ReadyDecision::Wait
    );
    assert_eq!(
        barrier.candidate(180_999, 2, joined.iter().copied()),
        ReadyDecision::Wait
    );
    assert_eq!(
        barrier.candidate(181_000, 2, joined.iter().copied()),
        ReadyDecision::Expired
    );
    // So a second joiner cannot extend it again.
    assert_eq!(
        barrier.candidate(300_000, 3, [(true, true, None), (true, true, None)]),
        ReadyDecision::Expired
    );
}

#[test]
fn expired_barrier_releases_at_the_host_frame() {
    let (context, events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(3);
    let (ready_tx, mut ready_wire) = writer_pair();
    let (unready_tx, _unready_wire) = writer_pair();
    {
        let mut peers = context.peers.lock();
        let ready = peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "ready", ready_tx)
            .unwrap();
        peers.sessions.connect_sim_seat(ready.seat);
        let unready = peers
            .sessions
            .claim_seat(PeerOwner::Native([2; 32]), "unready", unready_tx)
            .unwrap();
        peers.sessions.connect_sim_seat(unready.seat);
        peers.readiness.host_frame = Some(10);
        peers.sessions.record_snapshot_sent(ready.seat, 10);
        peers
            .sessions
            .record_ready(ready.seat, ready.generation, 10, Some(10))
            .unwrap();
    }
    let begin = {
        let mut peers = context.peers.lock();
        assert!(
            super::maybe_begin_sim_locked(&mut peers, 0)
                .unwrap()
                .is_none()
        );
        super::maybe_begin_sim_locked(&mut peers, super::server_protocol::READY_BUDGET_MS)
            .unwrap()
            .expect("the barrier expired")
    };
    assert_eq!(begin.0, 10, "the release is the host frame");
    assert_eq!(begin.2.len(), 1, "only the ready peer keeps a writer");
    super::super::server_dispatch::announce_begin_sim(&context, Some(begin));
    assert!(
        matches!(
            ready_wire.try_recv().unwrap().msg,
            NetMsg::BeginSim { frame: 10, .. }
        ),
        "the ready peer is released at the host frame"
    );
    assert!(matches!(
        events.try_recv().unwrap(),
        NetEvent::BeginSim { frame: 10, .. }
    ));
}

#[test]
fn superseded_reader_teardown_cannot_connect_or_admit_successor() {
    let (context, events) = dispatch_test_context();
    let owner = PeerOwner::Native([1; 32]);
    let (sender, _old_wire) = writer_pair();
    let first = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "old", sender)
        .unwrap();
    let (sender, mut next_wire) = writer_pair();
    let next = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "next", sender)
        .unwrap();
    super::release_peer_session(&context, PlayerId(first.seat), owner, first.generation);
    assert_eq!(
        context.peers.lock().sessions.generation(&next.seat),
        Some(&next.generation)
    );
    assert!(!context.peers.lock().sessions.is_sim_connected(&next.seat));
    assert!(events.try_recv().is_err());
    assert!(next_wire.try_recv().is_err());
}

#[tokio::test]
async fn inactive_reader_drains_terminal_frames_after_buffered_input_without_restarting_writer() {
    use robin_engine::multiplayer::{NetMsg, SnapshotTransitionId, SnapshotTransitionPayload};
    for mode in ["commit", "reconnect", "replacement", "release"] {
        let (context, events) = dispatch_test_context();
        let owner = PeerOwner::Native([1; 32]);
        let (sender, mut wire) = writer_pair();
        let claim = context
            .peers
            .lock()
            .sessions
            .claim_seat(owner, "old", sender)
            .unwrap();
        let id = SnapshotTransitionId {
            session_id: context.session_id,
            sequence: 1,
        };
        if mode == "commit" {
            context
                .peers
                .lock()
                .transitions
                .begin(PendingSnapshotTransition {
                    id,
                    payload: SnapshotTransitionPayload::Save {
                        mission_id: 7,
                        save_bytes: vec![1],
                        state_hash: 0,
                    },
                    awaiting: HashSet::from([claim.seat]),
                    answered: HashSet::new(),
                    started_ms: 0,
                    deadline_ms: u64::MAX,
                });
        }
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut delivered = Vec::new();
        let writes_started = AtomicU32::new(0);
        let writer = async {
            writes_started.fetch_add(1, super::Ordering::Relaxed);
            started_tx.send(()).unwrap();
            while let Some(message) = wire.recv().await {
                // Keep draining asynchronous. The start signal proves the
                // original writer was already waiting on its queue before
                // authority loss; this is not a partial-QUIC-write test.
                tokio::task::yield_now().await;
                delivered.push(message.msg);
            }
            Ok(())
        };
        let reader = async {
            started_rx.await.unwrap();
            if mode == "commit" {
                super::dispatch_server_peer_message(
                    &context,
                    PlayerId(claim.seat),
                    claim.generation,
                    NetMsg::SnapshotTransitionReady { id },
                    0,
                )
                .unwrap();
                // The runtime releases the retained commit queues once the
                // frame is written; model that so the peer writer can finish.
                context.commit_drain.lock().take();
            } else {
                let _authority = context.session_dispatch.lock();
                let mut peers = context.peers.lock();
                peers
                    .sessions
                    .sender(&claim.seat)
                    .unwrap()
                    .try_send(NetMsg::ReconnectRequired {
                        reason: "test terminal reconnect".into(),
                    })
                    .unwrap();
                match mode {
                    "reconnect" => {
                        peers.sessions.detach_writer(&claim.seat).unwrap();
                    }
                    "replacement" => {
                        let (sender, _replacement_wire) = writer_pair();
                        peers
                            .sessions
                            .claim_seat(owner, "successor", sender)
                            .unwrap();
                    }
                    "release" => {
                        peers
                            .sessions
                            .release_seat_if_owner(claim.seat, owner, claim.generation)
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
            }
            // Models a second frame already buffered behind the final ack.
            // The production dispatcher denies it, and the production I/O
            // driver must not cancel the already-started writer as a result.
            let outcome = super::dispatch_server_peer_message(
                &context,
                PlayerId(claim.seat),
                claim.generation,
                NetMsg::Input {
                    origin_frame: 99,
                    command: super::PlayerCommand::Noop,
                },
                0,
            );
            assert!(matches!(
                outcome,
                Err(super::PeerDispatchFailure::Inactive { .. })
            ));
            Ok(super::peer_reader_dispatch_result(outcome)?.expect("reader lost authority"))
        };
        super::drive_server_peer_io(reader, writer, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(writes_started.load(super::Ordering::Relaxed), 1);
        assert_eq!(delivered.len(), 1, "{mode}");
        if mode == "commit" {
            assert!(
                matches!(delivered[0], NetMsg::CommitSnapshotTransition { id: actual } if actual == id)
            );
            assert!(
                matches!(events.try_recv().unwrap(), NetEvent::CommitSnapshotTransition { id: actual } if actual == id)
            );
        } else {
            assert!(
                matches!(delivered[0], NetMsg::ReconnectRequired { .. }),
                "{mode}"
            );
        }
        assert!(
            events.try_recv().is_err(),
            "{mode}: unauthorized input reached host"
        );
        assert!(
            context
                .peers
                .lock()
                .sessions
                .readiness()
                .all(|(_, _, ready_frame)| ready_frame.is_none())
        );
    }
}

#[tokio::test]
async fn inactive_reader_bounds_a_stalled_terminal_writer() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let writer = async {
        started_tx.send(()).unwrap();
        std::future::pending::<Result<(), super::MultiplayerError>>().await
    };
    let reader = async {
        started_rx.await.unwrap();
        Ok(super::PeerReaderExit::Inactive)
    };
    let error = super::drive_server_peer_io(reader, writer, Duration::from_millis(10))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("timed out draining terminal frames")
    );
}

#[tokio::test]
async fn commit_frames_are_drained_before_the_endpoint_closes() {
    let (context, _events) = dispatch_test_context();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: context.session_id,
        sequence: 1,
    };
    let (tx1, mut rx1) = writer_pair();
    let writer1 = super::super::peer_limits::PeerWriter::new(
        1,
        1,
        tx1,
        Arc::new(tokio::sync::Semaphore::new(
            super::super::peer_limits::PEER_WRITER_QUEUE_BYTES,
        )),
    );
    let (tx2, mut rx2) = writer_pair();
    let writer2 = super::super::peer_limits::PeerWriter::new(
        2,
        1,
        tx2,
        Arc::new(tokio::sync::Semaphore::new(
            super::super::peer_limits::PEER_WRITER_QUEUE_BYTES,
        )),
    );
    // The host committed: queues are detached with a queued commit frame, but
    // the runtime has not closed the endpoint yet.
    super::commit_snapshot_transition(&context, Some((id, vec![(1, writer1), (2, writer2)])));
    assert!(matches!(
        rx1.try_recv().map(|frame| frame.msg),
        Ok(super::NetMsg::CommitSnapshotTransition { .. })
    ));
    assert!(matches!(
        rx2.try_recv().map(|frame| frame.msg),
        Ok(super::NetMsg::CommitSnapshotTransition { .. })
    ));
    assert!(!rx1.is_closed(), "writer queue stayed open through commit");

    let context = Arc::new(context);
    let drain_ctx = Arc::clone(&context);
    let task = tokio::spawn(async move {
        super::await_commit_frame_drains(&drain_ctx, Duration::from_secs(5)).await;
    });
    // One seat wrote its frame; the drain must still hold the endpoint for the
    // other seat.
    super::notify_commit_frame_written(&context, 1);
    tokio::task::yield_now().await;
    assert!(
        !task.is_finished(),
        "drain released before every seat wrote"
    );
    super::notify_commit_frame_written(&context, 2);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("drain released once every seat notified")
        .unwrap();
    assert!(
        rx1.is_closed(),
        "retained writer queues close after the drain"
    );
    assert!(rx2.is_closed());
    assert!(context.commit_drain.lock().is_none());
}

#[tokio::test]
async fn commit_drain_deadline_releases_a_peer_that_never_writes() {
    let (context, _events) = dispatch_test_context();
    let (tx, _rx) = writer_pair();
    let writer = super::super::peer_limits::PeerWriter::new(
        1,
        1,
        tx,
        Arc::new(tokio::sync::Semaphore::new(
            super::super::peer_limits::PEER_WRITER_QUEUE_BYTES,
        )),
    );
    *context.commit_drain.lock() = Some(super::CommitDrain {
        senders: vec![(1, writer)],
        written: HashMap::from([(1, Arc::new(tokio::sync::Notify::new()))]),
    });
    let context = Arc::new(context);
    tokio::time::timeout(
        Duration::from_secs(1),
        super::await_commit_frame_drains(&context, Duration::from_millis(10)),
    )
    .await
    .expect("bounded drain released at its deadline, not indefinitely");
    assert!(context.commit_drain.lock().is_none());
}

#[tokio::test]
async fn disconnected_peer_does_not_stall_the_commit_drain() {
    let (context, _events) = dispatch_test_context();
    let (tx, rx) = writer_pair();
    let writer = super::super::peer_limits::PeerWriter::new(
        1,
        1,
        tx,
        Arc::new(tokio::sync::Semaphore::new(
            super::super::peer_limits::PEER_WRITER_QUEUE_BYTES,
        )),
    );
    *context.commit_drain.lock() = Some(super::CommitDrain {
        senders: vec![(1, writer)],
        written: HashMap::from([(1, Arc::new(tokio::sync::Notify::new()))]),
    });
    // The peer writer ended on a lost connection before writing a commit
    // frame, releasing the drain just like a successful write would.
    super::notify_commit_frame_written(&context, 1);
    let context = Arc::new(context);
    tokio::time::timeout(
        Duration::from_millis(200),
        super::await_commit_frame_drains(&context, Duration::from_secs(30)),
    )
    .await
    .expect("a disconnected peer released the drain immediately");
    assert!(context.commit_drain.lock().is_none());
    assert!(rx.is_closed());
}

#[tokio::test]
async fn independent_writer_failure_releases_generation_and_allows_snapshot_reconnect() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([1; 32]);
    let (sender, mut receiver) = writer_pair();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "peer", sender.clone())
        .unwrap();
    let reader = std::future::pending::<Result<super::PeerReaderExit, super::MultiplayerError>>();
    let writer = async move {
        receiver.close();
        Err(super::MultiplayerError::LocalState(
            "independent stream write failure".into(),
        ))
    };
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        super::drive_server_peer_io(reader, writer, Duration::from_secs(1)),
    )
    .await
    .unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("independent stream write failure")
    );
    assert!(sender.is_closed());
    // This is the same unconditional teardown used by the socket adapter,
    // after either half ends. The reader has never produced an EOF.
    super::release_peer_session(&context, PlayerId(claim.seat), owner, claim.generation);
    assert!(context.peers.lock().sessions.sender(&claim.seat).is_none());
    let (replacement, _replacement_rx) = writer_pair();
    let reconnect = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "peer", replacement)
        .unwrap();
    assert_eq!(reconnect.seat, claim.seat);
    assert_eq!(reconnect.kind, SeatClaimKind::Reconnect);
    assert_ne!(reconnect.generation, claim.generation);
}

#[test]
fn snapshot_tracker_rejects_wrong_acks_and_treats_duplicates_as_no_ops() {
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: super::MultiplayerSessionId([4; 32]),
        sequence: 1,
    };
    let mut transitions = super::SnapshotTransitions::default();
    transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 7,
            save_bytes: vec![1],
            state_hash: 0,
        },
        awaiting: HashSet::from([1, 2]),
        answered: HashSet::new(),
        started_ms: 0,
        deadline_ms: u64::MAX,
    });
    let wrong_id = robin_engine::multiplayer::SnapshotTransitionId { sequence: 2, ..id };
    assert!(transitions.acknowledge(PlayerId(1), wrong_id).is_err());
    assert!(transitions.acknowledge(PlayerId(3), id).is_err());
    assert_eq!(
        transitions.pending().unwrap().awaiting,
        HashSet::from([1, 2])
    );
    transitions.acknowledge(PlayerId(1), id).unwrap();
    // A duplicate ack is a no-op: it must never turn a recoverable session into
    // a protocol failure.
    transitions.acknowledge(PlayerId(1), id).unwrap();
    assert!(transitions.take_completed().is_none());
    transitions.retain_for_reconnect(1);
    transitions.acknowledge(PlayerId(2), id).unwrap();
    assert!(transitions.take_completed().is_none());
    transitions.acknowledge(PlayerId(1), id).unwrap();
    assert_eq!(transitions.take_completed(), Some(id));
    assert_eq!(transitions.take_completed(), None);
}

#[test]
fn expired_transition_evicts_absent_seats_and_completes_the_barrier() {
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: super::MultiplayerSessionId([9; 32]),
        sequence: 1,
    };
    let mut transitions = super::SnapshotTransitions::default();
    transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 4,
            save_bytes: vec![1, 2, 3],
            state_hash: 0,
        },
        awaiting: HashSet::from([1, 2]),
        answered: HashSet::new(),
        // The wait is measured from the start, not reconstructed from the
        // deadline and the payload budget.
        started_ms: 1_000,
        deadline_ms: 61_000,
    });
    transitions.acknowledge(PlayerId(1), id).unwrap();
    assert!(
        transitions.expire(60_999).is_none(),
        "a live barrier must not evict before its deadline"
    );
    let expired = transitions.expire(61_000).expect("deadline reached");
    assert_eq!(expired.id, id);
    assert_eq!(expired.evicted, vec![2]);
    assert_eq!(expired.waited_ms, 60_000);
    assert_eq!(expired.payload_bytes, 3);
    // Eviction is not a protocol failure: the evicted seat may ack late, or
    // when it re-admits from a snapshot.
    transitions.acknowledge(PlayerId(2), id).unwrap();
    assert_eq!(transitions.take_completed(), Some(id));
    assert!(transitions.pending().is_none());
}

#[test]
fn transition_budget_scales_with_payload_size() {
    use robin_engine::multiplayer::SnapshotTransitionPayload;
    let empty = SnapshotTransitionPayload::Save {
        mission_id: 1,
        save_bytes: Vec::new(),
        state_hash: 0,
    };
    let large = SnapshotTransitionPayload::Save {
        mission_id: 1,
        save_bytes: vec![0; 300_000],
        state_hash: 0,
    };
    assert_eq!(
        super::super::server_protocol::transition_budget_ms(&empty),
        robin_engine::multiplayer::TRANSITION_COMMIT_MS
    );
    assert!(
        super::super::server_protocol::transition_budget_ms(&large)
            > robin_engine::multiplayer::TRANSITION_COMMIT_MS
    );
}

#[track_caller]
fn recv_matching(
    receiver: &Receiver<NetEvent>,
    timeout: Duration,
    mut predicate: impl FnMut(&NetEvent) -> bool,
) -> NetEvent {
    let deadline = Instant::now() + timeout;
    let mut skipped = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match receiver.recv_timeout(remaining) {
            Ok(event) => event,
            Err(error) => {
                panic!("timed out waiting for multiplayer event: {error}; observed {skipped:?}")
            }
        };
        if predicate(&event) {
            return event;
        }
        skipped.push(event);
    }
}

fn claim_test_seat(peers: &mut ServerPeers, seat: u8) {
    let (sender, _receiver) = writer_pair();
    let claim = peers
        .sessions
        .claim_seat(PeerOwner::Native([seat; 32]), "test peer", sender)
        .unwrap();
    assert_eq!(claim.seat, seat);
}

#[test]
fn native_server_gameplay_rejects_wrong_direction_messages() {
    assert!(validate_server_gameplay_wire_msg(&super::NetMsg::Note("legal".into())).is_ok());
    assert!(
        validate_server_gameplay_wire_msg(&super::NetMsg::ContentRequest(
            robin_engine::multiplayer::ContentRequest {
                full_mod_sha256: [1; 32],
                resume_offset: 0,
            }
        ))
        .unwrap_err()
        .to_string()
        .contains("ordinary peer session")
    );
    assert!(
        validate_server_gameplay_wire_msg(&super::NetMsg::StateHash(
            robin_engine::multiplayer::StateHashReport {
                frame: 1,
                hash: Some(2),
                clock_frame: Some(3),
                ms_until_next_frame: Some(4),
            }
        ))
        .unwrap_err()
        .to_string()
        .contains("invalid server-session message")
    );
    assert!(
        validate_server_gameplay_wire_msg(&super::NetMsg::Hello {
            protocol_version: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            nickname: "late".into(),
            browser_auth: None,
        })
        .unwrap_err()
        .to_string()
        .contains("invalid server-session message")
    );

    assert!(
        validate_server_gameplay_outbound(&super::NetOutbound::StateHash(
            robin_engine::multiplayer::StateHashReport {
                frame: 1,
                hash: Some(2),
                clock_frame: Some(3),
                ms_until_next_frame: Some(4),
            }
        ))
        .is_ok()
    );
    assert!(
        validate_server_gameplay_outbound(&super::NetOutbound::ContentPrepared {
            full_mod_sha256: [1; 32],
        })
        .unwrap_err()
        .to_string()
        .contains("client-only")
    );
}

#[test]
fn peer_inputs_reject_host_authoritative_commands_before_broadcast() {
    let error = validate_peer_command_authority(
        PlayerId(2),
        &robin_engine::player_command::PlayerCommand::ConnectSeat {
            player_id: PlayerId(7),
            nickname: "forged".to_string(),
        },
    )
    .expect_err("a peer must not author transport seat lifecycle");
    assert!(error.to_string().contains("host-authoritative"));

    validate_peer_command_authority(
        PlayerId(2),
        &robin_engine::player_command::PlayerCommand::CrouchDown,
    )
    .expect("ordinary seat input remains admissible");
}

#[test]
fn failed_campaign_server_start_keeps_handoff_and_releases_lease() {
    let campaign = super::MultiplayerCampaignSession::default();
    let key = iroh::SecretKey::from_bytes(&[3; 32]);
    let continuation = HostSessionContinuation {
        host_endpoint_id: key.public(),
        session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
        expected_players: 2,
        owner_seats: std::collections::HashMap::from([(PeerOwner::Native([8; 32]), 1)]),
        relay_url: None,
    };
    super::publish_host_session_continuation(campaign.state(), continuation.clone());
    let (_channels, server_channels) = crate::multiplayer::NetChannels::new_server();
    let result = super::start_server_inner(
        &campaign,
        key,
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 42,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 3,
            browser_join_enabled: false,
        },
        server_channels,
        None,
    );
    let Err(error) = result else {
        panic!("mismatched replacement unexpectedly started");
    };
    assert!(error.to_string().contains("expects 2 players"));
    let pending = super::pending_host_session_continuation(
        campaign.state(),
        continuation.host_endpoint_id,
        2,
    )
    .unwrap()
    .unwrap();
    assert_eq!(pending.owner_seats, continuation.owner_seats);
    assert!(campaign.reserve_server().is_ok());
}

#[test]
fn replacement_transport_seeds_exact_authenticated_seats() {
    let browser = PeerOwner::Browser([7; 32]);
    let native = PeerOwner::Native([8; 32]);
    let continuation = HostSessionContinuation {
        host_endpoint_id: iroh::SecretKey::from_bytes(&[3; 32]).public(),
        session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
        expected_players: 3,
        owner_seats: std::collections::HashMap::from([(browser, 1), (native, 2)]),
        relay_url: None,
    };
    let mut peers = ServerPeers::from_continuation(&continuation);

    let (browser_tx, _browser_rx) = writer_pair();
    let browser_claim = peers
        .sessions
        .claim_seat(browser, "renamed browser", browser_tx)
        .unwrap();
    let (native_tx, _native_rx) = writer_pair();
    let native_claim = peers
        .sessions
        .claim_seat(native, "renamed native", native_tx)
        .unwrap();

    assert_eq!(browser_claim.seat, 1);
    assert_eq!(browser_claim.kind, SeatClaimKind::Reconnect);
    assert_eq!(native_claim.seat, 2);
    assert_eq!(native_claim.kind, SeatClaimKind::Reconnect);
    let (intruder_tx, _intruder_rx) = writer_pair();
    assert!(
        peers
            .sessions
            .claim_seat(PeerOwner::Browser([9; 32]), "same nickname", intruder_tx)
            .is_err(),
        "a replacement session may not allocate beyond its retained roster"
    );
}

#[test]
fn snapshot_transition_waits_for_every_current_peer() {
    let session_id = robin_engine::multiplayer::MultiplayerSessionId([4; 32]);
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id,
        sequence: 2,
    };
    let mut peers = ServerPeers::new(3);
    for seat in [1, 2] {
        claim_test_seat(&mut peers, seat);
    }
    peers.transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 7,
            save_bytes: vec![1, 2, 3],
            state_hash: 0,
        },
        awaiting: HashSet::from([1, 2]),
        answered: HashSet::new(),
        started_ms: 0,
        deadline_ms: u64::MAX,
    });

    assert!(take_committed_snapshot_transition(&mut peers).is_none());
    peers.transitions.acknowledge(PlayerId(1), id).unwrap();
    assert!(take_committed_snapshot_transition(&mut peers).is_none());
    peers.transitions.acknowledge(PlayerId(2), id).unwrap();
    let (committed_id, senders) =
        take_committed_snapshot_transition(&mut peers).expect("all peers acknowledged");
    assert_eq!(committed_id, id);
    assert_eq!(senders.len(), 2);
    assert_eq!(peers.sessions.senders().count(), 0);
    assert!(peers.transitions.pending().is_none());
}

#[test]
fn snapshot_transition_commit_resets_readiness_for_next_mission() {
    let session_id = robin_engine::multiplayer::MultiplayerSessionId([4; 32]);
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id,
        sequence: 2,
    };
    let mut peers = ServerPeers::new(3);
    let mut generations = HashMap::new();
    for seat in [1u8, 2] {
        let (sender, _receiver) = writer_pair();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([seat; 32]), "test peer", sender)
            .unwrap();
        assert_eq!(claim.seat, seat);
        peers.sessions.connect_sim_seat(seat);
        generations.insert(seat, claim.generation);
    }

    // Mission 1: both peers ready, host ready -> barrier releases.
    peers.readiness.host_frame = Some(0);
    for seat in [1u8, 2] {
        peers.sessions.record_snapshot_sent(seat, 0);
        peers
            .sessions
            .record_ready(seat, generations[&seat], 0, Some(0))
            .unwrap();
    }
    let begin = super::maybe_begin_sim_locked(&mut peers, 1_000).unwrap();
    let (begin_frame, start_epoch_ms, senders) = begin.expect("mission 1 should begin");
    assert_eq!(begin_frame, 0);
    assert!(start_epoch_ms > 0);
    assert_eq!(senders.len(), 2);
    assert!(peers.readiness.begun.is_some());

    // HQ return / replacement mission: snapshot transition commits.
    peers.transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 7,
            save_bytes: vec![1, 2, 3],
            state_hash: 0,
        },
        awaiting: HashSet::from([1, 2]),
        answered: HashSet::new(),
        started_ms: 0,
        deadline_ms: u64::MAX,
    });
    peers.transitions.acknowledge(PlayerId(1), id).unwrap();
    peers.transitions.acknowledge(PlayerId(2), id).unwrap();
    let (committed_id, detached) =
        take_committed_snapshot_transition(&mut peers).expect("all peers acknowledged");
    assert_eq!(committed_id, id);
    assert_eq!(detached.len(), 2);

    // After commit the barrier must be reset for the replacement mission.
    assert!(
        peers.readiness.begun.is_none(),
        "stale begun blocks next mission announce_begin_sim"
    );
    assert!(
        peers.readiness.host_frame.is_none(),
        "host frame must be re-announced for new mission"
    );
    assert!(
        peers
            .sessions
            .readiness()
            .all(|(_in_sim, _attached, ready)| ready.is_none()),
        "stale ready flags must not leak into next mission"
    );

    // Mission 2: peers reconnect (fresh writers) and host sends ReadyToSim again.
    let mut generations2 = HashMap::new();
    for seat in [1u8, 2] {
        let (sender, _receiver) = writer_pair();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([seat; 32]), "test peer", sender)
            .unwrap();
        generations2.insert(claim.seat, claim.generation);
        peers.sessions.connect_sim_seat(claim.seat);
        peers.sessions.record_snapshot_sent(claim.seat, 0);
        peers
            .sessions
            .record_ready(claim.seat, claim.generation, 0, Some(0))
            .unwrap();
    }
    peers.readiness.host_frame = Some(0);
    let begin2 = super::maybe_begin_sim_locked(&mut peers, 2_000).unwrap();
    let (frame2, epoch2, senders2) = begin2.expect("mission 2 must produce fresh begin");
    assert_eq!(frame2, 0);
    assert!(epoch2 > 0);
    assert_eq!(senders2.len(), 2);
}

#[test]
fn disconnected_transition_peer_must_ack_again_after_reconnect() {
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: robin_engine::multiplayer::MultiplayerSessionId([6; 32]),
        sequence: 1,
    };
    let mut peers = ServerPeers::new(1);
    peers.transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 3,
            save_bytes: vec![4, 5],
            state_hash: 0,
        },
        awaiting: HashSet::new(),
        answered: HashSet::new(),
        started_ms: 0,
        deadline_ms: u64::MAX,
    });

    retain_transition_peer_for_reconnect(&mut peers, 1);
    assert!(peers.transitions.pending().unwrap().awaiting.contains(&1));
    assert!(take_committed_snapshot_transition(&mut peers).is_none());
}

#[test]
fn authenticated_owner_reclaims_and_replaces_only_its_original_seat() {
    let mut peers = ServerPeers::new(3);
    let owner = PeerOwner::Browser([7; 32]);
    let other = PeerOwner::Browser([8; 32]);
    let (first_tx, _first_rx) = writer_pair();
    let first = peers.sessions.claim_seat(owner, "Robin", first_tx).unwrap();
    let seat = first.seat;
    let generation = first.generation;
    assert_eq!(seat, 1);
    assert_eq!(first.kind, SeatClaimKind::Fresh);
    assert!(peers.sessions.connect_sim_seat(seat));

    let (replacement_tx, _replacement_rx) = writer_pair();
    let replacement = peers
        .sessions
        .claim_seat(owner, "Robin renamed", replacement_tx)
        .unwrap();
    let replacement_seat = replacement.seat;
    let replacement_generation = replacement.generation;
    assert_eq!(replacement_seat, seat);
    assert_eq!(replacement.kind, SeatClaimKind::ActiveReplacement);
    assert!(peers.sessions.is_sim_connected(&seat));
    assert_ne!(replacement_generation, generation);
    assert_eq!(
        peers
            .sessions
            .release_seat_if_owner(seat, owner, generation),
        None
    );

    assert_eq!(
        peers
            .sessions
            .release_seat_if_owner(seat, owner, replacement_generation),
        Some(true)
    );
    let (other_tx, _other_rx) = writer_pair();
    let other_claim = peers
        .sessions
        .claim_seat(other, "Robin renamed", other_tx)
        .unwrap();
    let other_seat = other_claim.seat;
    assert_eq!(
        other_seat, 2,
        "a matching nickname grants no seat authority"
    );

    let (rejoin_tx, _rejoin_rx) = writer_pair();
    let rejoined = peers
        .sessions
        .claim_seat(owner, "New name", rejoin_tx)
        .unwrap();
    let rejoined_seat = rejoined.seat;
    assert_eq!(rejoined_seat, seat);
    assert_eq!(rejoined.kind, SeatClaimKind::Reconnect);
}

#[test]
fn real_iroh_seat_connects_and_ready_begins_gameplay() {
    let (server_in_tx, server_in_rx) = event_channel();
    let (server_out_tx, server_out_rx) = channel();
    let mut server = start_server_with_key(
        iroh::SecretKey::generate(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 7,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: Some("en-US".into()),
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: server_in_tx,
            outgoing_rx: server_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            // A peer readies only for a frame the host sent it.
            initial_snapshot: Arc::new(StdMutex::new(Some(InitialSnapshotData {
                frame: 0,
                state_hash: 0,
                engine_bytes: vec![1, 2, 3],
            }))),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start real iroh host");
    let (client_in_tx, client_in_rx) = event_channel();
    let (client_out_tx, client_out_rx) = channel();
    let mut client = connect_client_with_key(
        iroh::SecretKey::generate(),
        server.connect_string(),
        "alice".into(),
        client_in_tx,
        client_out_rx,
    )
    .expect("connect client");
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(event, NetEvent::AssignedLocalSeat(PlayerId(1)))
    });
    server_out_tx
        .send(NetOutbound::ReadyToSim { frame: 0 })
        .unwrap();
    recv_matching(&server_in_rx, Duration::from_secs(10), |event| {
        matches!(
            event,
            NetEvent::Input { input, .. }
                if matches!(
                    input.command,
                    robin_engine::player_command::PlayerCommand::ConnectSeat {
                        player_id: PlayerId(1),
                        ..
                    }
                )
        )
    });
    client_out_tx
        .send(NetOutbound::ReadyToSim { frame: 0 })
        .unwrap();
    server_out_tx
        .send(NetOutbound::ReadyToSim { frame: 0 })
        .unwrap();
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(event, NetEvent::BeginSim { .. })
    });
    server.shutdown();
    recv_matching(
        &client_in_rx,
        Duration::from_secs(10),
        |event| matches!(event, NetEvent::Fatal(error) if error.to_string().contains("The host has left the game.")),
    );
    client.shutdown();
}

#[test]
fn five_player_coop_routes_chat_and_peer_latency() {
    let (server_in_tx, server_in_rx) = event_channel();
    let (_server_out_tx, server_out_rx) = channel();
    let mut config = robin_engine::engine::SimConfig::default();
    config.coop.players = 5;
    let mut server = start_server_with_key(
        iroh::SecretKey::generate(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 7,
            sim_config: config,
            speech_timing_locale: None,
            expected_players: 5,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: server_in_tx,
            outgoing_rx: server_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start five player host");
    let mut clients = Vec::new();
    for seat in 1..5 {
        let (incoming, rx) = event_channel();
        let (tx, outgoing) = channel();
        let client = connect_client_with_key(
            iroh::SecretKey::generate(),
            server.connect_string(),
            format!("player{seat}"),
            incoming,
            outgoing,
        )
        .unwrap();
        recv_matching(
            &rx,
            Duration::from_secs(15),
            |event| matches!(event,NetEvent::AssignedLocalSeat(id) if id.0==seat),
        );
        clients.push((client, tx, rx));
    }
    clients[3]
        .1
        .send(NetOutbound::Chat {
            text: "hello team".into(),
        })
        .unwrap();
    recv_matching(
        &server_in_rx,
        Duration::from_secs(15),
        |event| matches!(event,NetEvent::Note(text) if text=="player4: hello team"),
    );
    for (_, _, rx) in &clients {
        recv_matching(
            rx,
            Duration::from_secs(15),
            |event| matches!(event,NetEvent::Note(text) if text=="player4: hello team"),
        );
    }
    clients[0]
        .1
        .send(NetOutbound::Latency {
            to: PlayerId(4),
            nonce: 1234,
            reply: false,
        })
        .unwrap();
    recv_matching(&clients[3].2, Duration::from_secs(15), |event| {
        matches!(
            event,
            NetEvent::Latency {
                from: PlayerId(1),
                nonce: 1234,
                reply: false
            }
        )
    });
    clients[3]
        .1
        .send(NetOutbound::Latency {
            to: PlayerId(1),
            nonce: 1234,
            reply: true,
        })
        .unwrap();
    recv_matching(&clients[0].2, Duration::from_secs(15), |event| {
        matches!(
            event,
            NetEvent::Latency {
                from: PlayerId(4),
                nonce: 1234,
                reply: true
            }
        )
    });
    for (client, _, _) in &mut clients {
        client.shutdown();
    }
    server.shutdown();
}

#[tokio::test]
async fn early_handshake_waits_for_restored_host_frame_before_connect_command() {
    let (context, events) = dispatch_test_context();
    context.frame_cursor.store(0, super::Ordering::Relaxed);
    let (sender, _wire) = writer_pair();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([6; 32]), "early", sender)
        .unwrap();
    super::connect_all_provisional_seats(&context);
    assert!(!context.peers.lock().sessions.is_sim_connected(&claim.seat));
    assert!(events.try_recv().is_err());
    context.frame_cursor.store(133, super::Ordering::Relaxed);
    let (outgoing, receiver) = unbounded_channel();
    outgoing
        .send(NetOutbound::ReadyToSim { frame: 133 })
        .unwrap();
    drop(outgoing);
    super::server_dispatch::run_server_outgoing_pump(Arc::new(context), receiver)
        .await
        .unwrap();
    assert!(matches!(events.try_recv().unwrap(), NetEvent::Input {
        server_frame: 133, origin_frame: 133, target_frame: 135, input,
    } if matches!(input.command, robin_engine::player_command::PlayerCommand::ConnectSeat { player_id, .. } if player_id == PlayerId(claim.seat))));
}

/// RH-013: a peer that handshook before the startup snapshot existed receives
/// it from the outgoing pump, so its ready is validated against a frame this
/// host really sent it - not refused as never sent.
#[tokio::test]
async fn snapshot_broadcast_records_the_frame_a_peer_may_ready_at() {
    let (context, _events) = dispatch_test_context();
    let (sender, mut wire) = writer_pair();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([8; 32]), "peer", sender)
        .unwrap();
    let context = Arc::new(context);
    let (outgoing, receiver) = unbounded_channel();
    outgoing
        .send(NetOutbound::InitialSnapshot {
            frame: 10,
            engine_bytes: vec![1, 2, 3],
            state_hash: 0,
        })
        .unwrap();
    drop(outgoing);
    super::server_dispatch::run_server_outgoing_pump(Arc::clone(&context), receiver)
        .await
        .unwrap();
    assert!(matches!(
        wire.try_recv().unwrap().msg,
        NetMsg::InitialSnapshot { frame: 10, .. }
    ));

    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: 10 },
        0,
    )
    .unwrap();
    assert_eq!(
        context.peers.lock().sessions.ready_frame(claim.seat),
        Some(10)
    );
    let error = super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: 11 },
        0,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("beyond the snapshot frame 10"),
        "{error}"
    );
    assert_eq!(
        context.peers.lock().sessions.ready_frame(claim.seat),
        Some(10)
    );
}

#[test]
fn gameplay_input_requires_both_host_and_peer_snapshot_readiness() {
    for (host_frame, peer_frame) in [
        (None, None),
        (None, Some(0)),
        (Some(133), None),
        (Some(133), Some(133)),
    ] {
        let (context, events) = dispatch_test_context();
        let (sender, _wire) = writer_pair();
        let claim = {
            let mut peers = context.peers.lock();
            let claim = peers
                .sessions
                .claim_seat(PeerOwner::Native([7; 32]), "early", sender)
                .unwrap();
            peers.readiness.host_frame = host_frame;
            if let Some(frame) = peer_frame {
                peers.sessions.record_snapshot_sent(claim.seat, frame);
                peers
                    .sessions
                    .record_ready(claim.seat, claim.generation, frame, host_frame)
                    .unwrap();
            }
            claim
        };
        context
            .frame_cursor
            .store(host_frame.unwrap_or(0), super::Ordering::Relaxed);
        super::dispatch_server_peer_message(
            &context,
            PlayerId(claim.seat),
            claim.generation,
            super::NetMsg::Input {
                origin_frame: peer_frame.unwrap_or(0),
                command: super::PlayerCommand::Noop,
            },
            0,
        )
        .unwrap();
        if host_frame.is_some() && peer_frame.is_some() {
            assert!(matches!(
                events.try_recv().unwrap(),
                NetEvent::Input {
                    server_frame: 133,
                    origin_frame: 133,
                    target_frame: 135,
                    ..
                }
            ));
        } else {
            assert!(events.try_recv().is_err());
        }
    }
}

#[test]
fn hostile_origin_frame_is_clamped_before_broadcast() {
    let (context, events) = dispatch_test_context();
    context.frame_cursor.store(100, super::Ordering::Relaxed);
    let (sender, _wire) = writer_pair();
    let claim = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([3; 32]), "peer", sender)
            .unwrap();
        peers.readiness.host_frame = Some(100);
        peers.sessions.record_snapshot_sent(claim.seat, 100);
        peers
            .sessions
            .record_ready(claim.seat, claim.generation, 100, Some(100))
            .unwrap();
        claim
    };
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::Input {
            origin_frame: u32::MAX,
            command: super::PlayerCommand::Noop,
        },
        0,
    )
    .unwrap();
    let limit = super::server_dispatch::PEER_INPUT_ORIGIN_LEAD_LIMIT_FRAMES;
    assert!(matches!(
        events.try_recv().unwrap(),
        NetEvent::Input {
            server_frame: 100,
            origin_frame,
            target_frame,
            ..
        } if origin_frame == 100 + limit
            && target_frame == 100 + limit + super::INPUT_DELAY_FRAMES
    ));
}

#[test]
fn story_modal_progress_recovers_authenticated_names_before_sim_seat_admission() {
    use robin_engine::multiplayer::{ModalInstanceId, ModalProgress, NetMsg};
    use robin_engine::player_command::ModalKind;
    let (context, events) = dispatch_test_context();
    let (sender, mut peer_wire) = writer_pair();
    let seat = context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([1; 32]), "slow reader", sender)
        .unwrap();
    assert!(!context.peers.lock().sessions.is_sim_connected(&seat.seat));
    super::super::server_dispatch::broadcast_modal_progress(
        &context,
        ModalProgress {
            instance: ModalInstanceId {
                session_id: context.session_id,
                opened_frame: 0,
                occurrence: 0,
            },
            kind: ModalKind::Dialog { dialog_id: 1 },
            accepted: [true, false, false, false, false],
            player_names: vec!["outdated saved name".into()],
        },
    )
    .unwrap();
    let NetEvent::ModalProgress(local) = events.try_recv().unwrap() else {
        panic!("missing host progress")
    };
    let NetMsg::ModalProgress(remote) = peer_wire.try_recv().unwrap().msg else {
        panic!("missing peer progress")
    };
    assert_eq!(local, remote);
    assert_eq!(remote.player_names, ["host", "slow reader"]);
    let recovery = context.peers.lock().modals.messages();
    assert!(
        matches!(recovery.as_slice(), [NetMsg::ModalProgress(progress)] if progress == &remote)
    );
    // Losing the socket does not lose the currently held story or its names.
    super::release_peer_session(
        &context,
        PlayerId(seat.seat),
        PeerOwner::Native([1; 32]),
        seat.generation,
    );
    let recovered = context.peers.lock().modals.messages();
    assert!(
        matches!(recovered.as_slice(), [NetMsg::ModalProgress(progress)] if progress == &remote)
    );
}

/// Facts the seat-mask assertions print when they fail: the published mask and
/// the transport state it is derived from.
fn seat_facts(context: &super::ServerContext) -> String {
    let peers = context.peers.lock();
    format!(
        "mask={:#b} sim_connected={:?} begun={} expected={}",
        context.session_seats.mask(),
        peers.sessions.sim_connected_seats().collect::<Vec<_>>(),
        peers.readiness.begun.is_some(),
        peers.sessions.expected_players(),
    )
}

/// A shared page may only await seats that are in this session's simulation.
/// The #43 capture found the host drawing a page at frame 0 of a restarted
/// mission and waiting for a seat that was still in `PeerWaitingForBegin`:
/// admitted, but not yet released into the mission, so it could not have seen
/// the page.
#[test]
fn session_seat_mask_withholds_a_seat_until_the_start_barrier_releases_it() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([11; 32]);
    let (sender, mut writer) = writer_pair();
    let claim = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(0);
        peers.sessions.claim_seat(owner, "peer", sender).unwrap()
    };

    // Admission puts the seat on the mission's stream, but its `BeginSim` has
    // not been released: it cannot simulate, so no page may await it.
    super::connect_all_provisional_seats(&context);
    assert!(
        context.peers.lock().sessions.is_sim_connected(&claim.seat),
        "{}",
        seat_facts(&context)
    );
    assert_eq!(
        context.session_seats.mask(),
        0b1,
        "a seat still waiting for BeginSim is not in the simulation: {}",
        seat_facts(&context)
    );

    // Ready plus the host frame releases the barrier, and the seat is released
    // into the mission on the same tick it is published.
    context
        .peers
        .lock()
        .sessions
        .record_snapshot_sent(claim.seat, 0);
    context
        .peers
        .lock()
        .sessions
        .record_ready(claim.seat, claim.generation, 0, Some(0))
        .unwrap();
    super::retry_begin_sim(&context);
    assert_eq!(
        context.session_seats.mask(),
        0b11,
        "the release puts the seat in the simulation: {}",
        seat_facts(&context)
    );
    // Admission also broadcast the seat's `ConnectSeat` input down the same
    // writer, so look for the release among the messages it queued.
    let queued = std::iter::from_fn(|| writer.try_recv().ok())
        .map(|frame| frame.msg)
        .collect::<Vec<_>>();
    assert!(
        queued
            .iter()
            .any(|message| matches!(message, super::super::NetMsg::BeginSim { .. })),
        "the published seat is exactly the seat the release reached: {queued:?}"
    );
}

/// A seat that leaves stops holding a page, and a full-snapshot
/// resynchronization drops every seat back to the host alone: both are changes
/// to the set the page counts, so both are published.
#[test]
fn session_seat_mask_shrinks_when_the_seat_leaves() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([12; 32]);
    let (sender, _writer) = writer_pair();
    let claim = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(0);
        peers.sessions.claim_seat(owner, "peer", sender).unwrap()
    };
    super::connect_all_provisional_seats(&context);
    context
        .peers
        .lock()
        .sessions
        .record_snapshot_sent(claim.seat, 0);
    context
        .peers
        .lock()
        .sessions
        .record_ready(claim.seat, claim.generation, 0, Some(0))
        .unwrap();
    super::retry_begin_sim(&context);
    assert_eq!(
        context.session_seats.mask(),
        0b11,
        "both seats are simulating: {}",
        seat_facts(&context)
    );

    super::release_peer_session(&context, PlayerId(claim.seat), owner, claim.generation);
    assert_eq!(
        context.session_seats.mask(),
        0b1,
        "a seat that left stops being awaited without spending a budget: {}",
        seat_facts(&context)
    );
}

#[test]
fn session_seat_mask_drops_every_seat_when_the_session_resynchronizes() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([13; 32]);
    let (sender, _writer) = writer_pair();
    let claim = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(0);
        peers.sessions.claim_seat(owner, "peer", sender).unwrap()
    };
    super::connect_all_provisional_seats(&context);
    context
        .peers
        .lock()
        .sessions
        .record_snapshot_sent(claim.seat, 0);
    context
        .peers
        .lock()
        .sessions
        .record_ready(claim.seat, claim.generation, 0, Some(0))
        .unwrap();
    super::retry_begin_sim(&context);
    assert_eq!(
        context.session_seats.mask(),
        0b11,
        "both seats are simulating: {}",
        seat_facts(&context)
    );

    super::super::server_dispatch::drop_all_peers_for_snapshot(&context, "resync test".into());
    assert_eq!(
        context.session_seats.mask(),
        0b1,
        "every peer must re-enter the replacement mission's start barrier: {}",
        seat_facts(&context)
    );
}

/// D07 / H36: the campaign owns one iroh endpoint for its whole lifetime. A
/// mission handoff rotates dispatch but never rebinds, so a joiner dialing the
/// address it froze at the first mission reaches the replacement mission's
/// dispatch with its durable seat intact.
#[test]
fn campaign_endpoint_survives_mission_rotation_and_frozen_addr_reconnects() {
    let campaign = super::MultiplayerCampaignSession::default();
    let key = iroh::SecretKey::from_bytes(&[9; 32]);

    let (first_in_tx, _first_in_rx) = event_channel();
    let (_first_out_tx, first_out_rx) = channel();
    let mut first = super::start_server_inner(
        &campaign,
        key.clone(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 7,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: first_in_tx,
            outgoing_rx: first_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start first campaign mission");
    let endpoint_id = first.endpoint_id();
    let frozen_addr = first.connect_string();

    // Preserve the session: publish the continuation, drain the commit and
    // rotate dispatch away, but leave the endpoint bound for mission 2.
    first.preserve_session_for_next_mission();
    first.shutdown();
    drop(first);

    let (_second_in_tx, _second_in_rx) = event_channel();
    let (second_out_tx, second_out_rx) = channel();
    let mut second = super::start_server_inner(
        &campaign,
        key,
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "S01_Not_VL".into(),
            mission_seed: 8,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: _second_in_tx,
            outgoing_rx: second_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start second campaign mission on the same endpoint");
    assert_eq!(second.endpoint_id(), endpoint_id);
    assert_eq!(second.connect_string(), frozen_addr);

    // The joiner dials the address it froze at mission 1 and is admitted to
    // mission 2's dispatch under its durable owner key.
    let (client_in_tx, client_in_rx) = event_channel();
    let (_client_out_tx, client_out_rx) = channel();
    let mut client = connect_client_with_key(
        iroh::SecretKey::from_bytes(&[5; 32]),
        &frozen_addr,
        "alice".into(),
        client_in_tx,
        client_out_rx,
    )
    .expect("reconnect with the frozen first-mission address");
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(event, NetEvent::AssignedLocalSeat(PlayerId(1)))
    });
    let _ = second_out_tx;
    client.shutdown();
    second.shutdown();
}

/// H39: a peer handler admitted by a finished mission runs on the campaign's
/// long-lived endpoint runtime, not the mission runtime, so it can outlive
/// `ServerHandle` while its connection is still open. It must not keep the
/// campaign transport lease: the old transport is retired at shutdown, and the
/// replacement mission must be able to take the lease before that stale task
/// finally observes cancellation.
#[test]
fn in_flight_peer_handler_from_a_finished_mission_does_not_block_the_next_mission() {
    let campaign = super::MultiplayerCampaignSession::default();
    let key = iroh::SecretKey::from_bytes(&[11; 32]);
    let (first_in_tx, _first_in_rx) = event_channel();
    let (_first_out_tx, first_out_rx) = channel();
    let mut first = super::start_server_inner(
        &campaign,
        key.clone(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 7,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: first_in_tx,
            outgoing_rx: first_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start the mission being left");
    // What `run_campaign_accept_loop` keeps alive per admitted peer.
    let retained_peer_handler = Arc::clone(&first.context);
    first.preserve_session_for_next_mission();
    first.shutdown();
    drop(first);

    let (_second_in_tx, _second_in_rx) = event_channel();
    let (_second_out_tx, second_out_rx) = channel();
    let mut second = super::start_server_inner(
        &campaign,
        key,
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "S01_Not_VL".into(),
            mission_seed: 8,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: _second_in_tx,
            outgoing_rx: second_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("the retired mission's peer task must not hold the campaign transport lease");
    second.shutdown();
    drop(retained_peer_handler);
}

/// H40 pre-fix failure mode (RED): the pre-fix bootstrap left the campaign on
/// the client's stale local launch mission, so `LevelAssets` carried the LOCAL
/// mission's navigation grid. `Engine::adopt_authoritative_snapshot` then
/// rejected the host's differing-mission snapshot with
/// `SnapshotRestoreError::FastGridLengthMismatch` — the deeper blocker behind
/// the transport-level `MissionMismatch`. This reproduces that exact failure at
/// the engine seam: a client engine built from the local launch mission's assets
/// rejects the host's mid-mission snapshot.
#[test]
fn local_launch_mission_assets_reject_host_snapshot_with_fast_grid_length_mismatch() {
    let mut profiles = robin_engine::profiles::ProfileManager::new();
    profiles
        .missions
        .push(robin_engine::profiles::MissionProfile {
            id: 1,
            mission_filename: "H01_Lin_VL".into(),
            mission_name: "Lincoln".into(),
            mission_type: robin_engine::profiles::MissionType::Historical,
            location: robin_engine::profiles::MissionLocation::Lincoln,
            ..Default::default()
        });
    profiles
        .missions
        .push(robin_engine::profiles::MissionProfile {
            id: 2,
            mission_filename: "S01_Not_VL".into(),
            mission_name: "Nottingham".into(),
            mission_type: robin_engine::profiles::MissionType::Historical,
            location: robin_engine::profiles::MissionLocation::Nottingham,
            ..Default::default()
        });
    let nottingham_idx = 1;
    let lincoln_loaded = robin_engine::level_data::LoadedLevel::hackable_from_json(
        br#"{"map_filename":"LincolnMap","spawn":[50,50],"spawn_player":false,
             "walkable_polygon":[[0,0],[640,0],[640,480],[0,480]]}"#,
    )
    .unwrap();
    let nottingham_loaded = robin_engine::level_data::LoadedLevel::hackable_from_json(
        br#"{"map_filename":"NottinghamMap","spawn":[50,50],"spawn_player":false,
             "walkable_polygon":[[0,0],[1024,0],[1024,384],[1024,768],[0,768]]}"#,
    )
    .unwrap();
    let sim_config = robin_engine::engine::SimConfig {
        script_enabled: false,
        ..Default::default()
    };
    let construct_test_engine = |campaign: robin_engine::campaign::Campaign,
                                 loaded: robin_engine::level_data::LoadedLevel|
     -> (
        robin_engine::engine::Engine,
        robin_engine::engine::LevelAssets,
    ) {
        let mut assets = robin_engine::engine::LevelAssets::new();
        assets.profile_manager = std::sync::Arc::new(profiles.clone());
        let engine = robin_engine::engine::Engine::new(robin_engine::engine::EngineArgs {
            campaign,
            level: robin_engine::engine::LevelLoadArgs {
                assets: &mut assets,
                level_directory: "",
                progress: &mut |_| {},
                loaded,
                bg_pixel_dims: (1024.0, 768.0),
            },
            ground_mark_sprite: None,
            titbit_row_frame_counts: Vec::new(),
            rng_seed: 8,
            original_rng_replay: None,
            sim_config,
        })
        .expect("construct test mission engine");
        (engine, assets)
    };

    // Host is mid-mission on Nottingham at frame 17.
    let host_campaign = robin_engine::campaign::Campaign {
        missions: (0..profiles.missions.len())
            .map(|index| robin_engine::mission::Mission {
                profile_idx: Some(index as u32),
                ..robin_engine::mission::Mission::new()
            })
            .collect(),
        current_mission_idx: Some(nottingham_idx),
        ..Default::default()
    };
    let (mut host_engine, host_assets) =
        construct_test_engine(host_campaign, nottingham_loaded.clone());
    for _ in 0..17 {
        host_engine
            .advance_frame_without_hash(
                &host_assets,
                robin_engine::engine::SimulationFrameInput::default(),
            )
            .expect("advance host engine to frame 17");
    }
    let host_snapshot_bytes = host_engine.encode_native_snapshot();

    // Pre-fix client: the campaign stayed on the local launch mission (Lincoln),
    // so its `LevelAssets` carry Lincoln's grid, not Nottingham's.
    let client_campaign = robin_engine::campaign::Campaign {
        missions: (0..profiles.missions.len())
            .map(|index| robin_engine::mission::Mission {
                profile_idx: Some(index as u32),
                ..robin_engine::mission::Mission::new()
            })
            .collect(),
        current_mission_idx: Some(0),
        ..Default::default()
    };
    let (_client_engine, client_assets) = construct_test_engine(client_campaign, lincoln_loaded);
    let decoded = robin_engine::engine::Engine::decode_native_snapshot(&host_snapshot_bytes)
        .expect("decode host frame-17 snapshot");
    let error = robin_engine::engine::Engine::adopt_authoritative_snapshot(decoded, &client_assets)
        .err()
        .expect(
            "the local launch mission's grid must reject the host's differing-mission snapshot",
        );
    assert!(
        matches!(
            error,
            robin_engine::engine::SnapshotRestoreError::FastGridLengthMismatch {
                component: robin_engine::engine::SnapshotGridComponent::Lines,
                ..
            }
        ),
        "pre-fix adoption must fail with FastGridLengthMismatch, got {error:?}"
    );
}

/// H40: a campaign client rejoining mid-campaign is launched with a stale
/// forced `--mission` (`H01_Lin_VL` / Lincoln) while the host is mid-mission
/// on a later map (`S01_Not_VL` / Nottingham). The client must accept the
/// host's Welcome mission, adopt that mission's index and `LevelAssets` grid
/// before engine construction (avoiding both `MissionMismatch` and
/// `FastGridLengthMismatch`), and reach an admitted running frame.
#[test]
fn mid_campaign_rejoin_adopts_host_mission_and_reaches_admitted_running_frame() {
    let mut profiles = robin_engine::profiles::ProfileManager::new();
    profiles
        .missions
        .push(robin_engine::profiles::MissionProfile {
            id: 1,
            mission_filename: "H01_Lin_VL".into(),
            mission_name: "Lincoln".into(),
            mission_type: robin_engine::profiles::MissionType::Historical,
            location: robin_engine::profiles::MissionLocation::Lincoln,
            ..Default::default()
        });
    profiles
        .missions
        .push(robin_engine::profiles::MissionProfile {
            id: 2,
            mission_filename: "S01_Not_VL".into(),
            mission_name: "Nottingham".into(),
            mission_type: robin_engine::profiles::MissionType::Historical,
            location: robin_engine::profiles::MissionLocation::Nottingham,
            ..Default::default()
        });
    let lincoln_idx = 0;
    let nottingham_idx = 1;
    let mut campaign = robin_engine::campaign::Campaign {
        missions: (0..profiles.missions.len())
            .map(|index| robin_engine::mission::Mission {
                profile_idx: Some(index as u32),
                ..robin_engine::mission::Mission::new()
            })
            .collect(),
        ..Default::default()
    };

    // Client session setup accepts the host's differing mission for a campaign
    // client (and continues to reject stale non-campaign joins).
    assert!(
        crate::game_session::multiplayer::session_setup::accepts_welcomed_mission(
            true,
            "S01_Not_VL",
            "H01_Lin_VL"
        ),
        "a campaign client must accept the host's Welcome mission instead of aborting at MissionMismatch"
    );
    assert!(
        !crate::game_session::multiplayer::session_setup::accepts_welcomed_mission(
            false,
            "S01_Not_VL",
            "H01_Lin_VL"
        ),
        "a non-campaign client must still reject a differing host mission"
    );

    // Build distinct level payloads for Lincoln (local launch, 4-sided walkable polygon)
    // and Nottingham (host mission, 5-sided walkable polygon) and construct the host engine.
    let lincoln_loaded = robin_engine::level_data::LoadedLevel::hackable_from_json(
        br#"{"map_filename":"LincolnMap","spawn":[50,50],"spawn_player":false,
             "walkable_polygon":[[0,0],[640,0],[640,480],[0,480]]}"#,
    )
    .unwrap();
    let nottingham_loaded = robin_engine::level_data::LoadedLevel::hackable_from_json(
        br#"{"map_filename":"NottinghamMap","spawn":[50,50],"spawn_player":false,
             "walkable_polygon":[[0,0],[1024,0],[1024,384],[1024,768],[0,768]]}"#,
    )
    .unwrap();

    let sim_config = robin_engine::engine::SimConfig {
        script_enabled: false,
        ..Default::default()
    };
    let construct_test_engine = |campaign: robin_engine::campaign::Campaign,
                                 loaded: robin_engine::level_data::LoadedLevel|
     -> (
        robin_engine::engine::Engine,
        robin_engine::engine::LevelAssets,
    ) {
        let mut assets = robin_engine::engine::LevelAssets::new();
        assets.profile_manager = std::sync::Arc::new(profiles.clone());
        let engine = robin_engine::engine::Engine::new(robin_engine::engine::EngineArgs {
            campaign,
            level: robin_engine::engine::LevelLoadArgs {
                assets: &mut assets,
                level_directory: "",
                progress: &mut |_| {},
                loaded,
                bg_pixel_dims: (1024.0, 768.0),
            },
            ground_mark_sprite: None,
            titbit_row_frame_counts: Vec::new(),
            rng_seed: 8,
            original_rng_replay: None,
            sim_config,
        })
        .expect("construct test mission engine");
        (engine, assets)
    };

    let mut host_campaign = campaign.clone();
    host_campaign.current_mission_idx = Some(nottingham_idx);
    let (mut host_engine, host_assets) =
        construct_test_engine(host_campaign, nottingham_loaded.clone());
    for _ in 0..17 {
        host_engine
            .advance_frame_without_hash(
                &host_assets,
                robin_engine::engine::SimulationFrameInput::default(),
            )
            .expect("advance host engine to frame 17");
    }
    let host_snapshot_bytes = host_engine.encode_native_snapshot();
    let host_hash = robin_engine::replay::state_hash(&host_engine);

    // Pre-engine mission selection on the rejoining client: adopt the host's
    // mission index on `campaign` BEFORE constructing `LevelAssets` and `Engine`.
    let (adopted_idx, adopted_location) =
        crate::game_session::bootstrap::adopt_campaign_client_mission(
            &mut campaign,
            &profiles,
            lincoln_idx,
            Some("S01_Not_VL"),
        );
    assert_eq!(
        adopted_idx, nottingham_idx,
        "the rejoining client adopts the host's Nottingham mission index"
    );
    assert_eq!(
        adopted_location,
        robin_engine::profiles::MissionLocation::Nottingham
    );
    assert_eq!(
        campaign.current_mission_idx,
        Some(nottingham_idx),
        "the campaign's current_mission_idx is aligned before level preparation"
    );

    // Construct the client engine from the adopted campaign mission and verify
    // that the host's frame-17 snapshot restores cleanly without FastGridLengthMismatch.
    let client_loaded = if campaign.current_mission_idx == Some(nottingham_idx) {
        nottingham_loaded
    } else {
        lincoln_loaded
    };
    let (_client_engine, client_assets) = construct_test_engine(campaign.clone(), client_loaded);
    let decoded_snapshot =
        robin_engine::engine::Engine::decode_native_snapshot(&host_snapshot_bytes)
            .expect("decode host frame-17 snapshot");
    let adopted_client_engine = robin_engine::engine::Engine::adopt_authoritative_snapshot(
        decoded_snapshot,
        &client_assets,
    )
    .expect("adopting the host snapshot must succeed without FastGridLengthMismatch");
    assert_eq!(
        robin_engine::replay::state_hash(&adopted_client_engine),
        host_hash,
        "the adopted client engine matches the host's authoritative state hash"
    );

    // Host campaign rotates from mission 1 (Lincoln) to mission 2 (Nottingham)
    // and is mid-mission at frame 17 when the client rejoins.
    let mp_campaign = super::MultiplayerCampaignSession::default();
    let key = iroh::SecretKey::from_bytes(&[12; 32]);
    let (first_in_tx, _first_in_rx) = event_channel();
    let (_first_out_tx, first_out_rx) = channel();
    let mut first = super::start_server_inner(
        &mp_campaign,
        key.clone(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "H01_Lin_VL".into(),
            mission_seed: 7,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: first_in_tx,
            outgoing_rx: first_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start mission 1 host");
    let frozen_addr = first.connect_string();
    first.preserve_session_for_next_mission();
    first.shutdown();
    drop(first);

    let (second_in_tx, second_in_rx) = event_channel();
    let (second_out_tx, second_out_rx) = channel();
    let initial_snapshot = Arc::new(StdMutex::new(Some(InitialSnapshotData {
        frame: 17,
        state_hash: 0,
        engine_bytes: vec![1, 2, 3],
    })));
    let session_seats = robin_engine::multiplayer::SessionSeats::default();
    let mut second = super::start_server_inner(
        &mp_campaign,
        key,
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "S01_Not_VL".into(),
            mission_seed: 8,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: second_in_tx,
            outgoing_rx: second_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(17)),
            initial_snapshot: Arc::clone(&initial_snapshot),
            session_seats: session_seats.clone(),
        },
        None,
    )
    .expect("start mission 2 host on the same campaign endpoint");

    let (client_in_tx, client_in_rx) = event_channel();
    let (client_out_tx, client_out_rx) = channel();
    let mut client = connect_client_with_key(
        iroh::SecretKey::from_bytes(&[13; 32]),
        &frozen_addr,
        "peer1".into(),
        client_in_tx,
        client_out_rx,
    )
    .expect("rejoin client with stale local launch mission");
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(event, NetEvent::AssignedLocalSeat(PlayerId(1)))
    });
    let metadata = client
        .session_metadata()
        .expect("rejoining client receives host Welcome metadata");
    assert_eq!(
        metadata.mission_id, "S01_Not_VL",
        "the client adopts the host's Welcome mission identity"
    );

    second_out_tx
        .send(NetOutbound::ReadyToSim { frame: 17 })
        .unwrap();
    recv_matching(&second_in_rx, Duration::from_secs(10), |event| {
        matches!(
            event,
            NetEvent::Input { input, .. }
                if matches!(
                    input.command,
                    robin_engine::player_command::PlayerCommand::ConnectSeat {
                        player_id: PlayerId(1),
                        ..
                    }
                )
        )
    });

    client_out_tx
        .send(NetOutbound::ReadyToSim { frame: 17 })
        .unwrap();
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(
            event,
            NetEvent::BeginSim {
                frame: 17,
                start_epoch_ms: _
            }
        )
    });
    assert_eq!(
        session_seats.mask(),
        0b11,
        "both host and rejoining peer are admitted into the running simulation"
    );

    client.shutdown();
    second.shutdown();
}

/// Finding 2: a failed thread spawn must not leave a dead context installed as
/// the accept loop's dispatch (which would route every opening to a corpse).
#[test]
fn failed_mission_spawn_never_installs_dispatch() {
    let (context, _events) = dispatch_test_context();
    let dispatch = super::Mutex::new(None);
    let failed = super::install_mission_dispatch(
        &dispatch,
        Arc::new(context),
        Err(std::io::Error::other("spawn failed")),
    );
    assert!(failed.is_err());
    assert!(dispatch.lock().is_none());

    let (context, _events) = dispatch_test_context();
    let spawned = std::thread::spawn(|| {});
    let handle = super::install_mission_dispatch(&dispatch, Arc::new(context), Ok(spawned))
        .expect("successful spawn installs dispatch");
    assert!(dispatch.lock().is_some());
    handle.join().unwrap();
}

/// Finding 3: an in-flight connection must not claim a seat on a mission that
/// shutdown has already retired, even while its commit drain is still running.
#[test]
fn retired_generation_refuses_stale_admission() {
    let (context, _events) = dispatch_test_context();
    let dispatch = super::Mutex::new(None);
    let context = Arc::new(context);
    *dispatch.lock() = Some(Arc::clone(&context));

    super::retire_dispatch(&dispatch, &context.cancellation);
    assert!(dispatch.lock().is_none());
    assert!(context.cancellation.load(super::Ordering::Acquire));

    let error = super::prepare_peer_session(&context, PeerOwner::Native([3; 32]), "stale")
        .expect_err("a retired generation admits no new seats");
    assert!(error.to_string().contains("shutting down"));
}

// ─── Peer-driven queue bounds ───────────────────────────────────────
//
// The policy under test is the one recorded in `native/peer_limits.rs`: one
// peer's full queue costs that peer (eviction, reconnect) or its diagnostic
// traffic, never the host or another seat.

use super::super::peer_limits::{
    MAX_INPUTS_PER_SEAT_FRAME, PEER_BYTE_BUDGET, PEER_MESSAGE_BUDGET, PEER_WRITER_QUEUE_FRAMES,
};
use crate::multiplayer::{MultiplayerError, PeerLimit};

/// Admit one authenticated, ready, simulating seat with a live writer queue.
fn ready_seat(
    context: &super::ServerContext,
    seat: u8,
) -> (
    super::SeatClaim,
    tokio::sync::mpsc::Receiver<super::super::peer_limits::QueuedFrame>,
) {
    let (sender, receiver) = writer_pair();
    let mut peers = context.peers.lock();
    let claim = peers
        .sessions
        .claim_seat(PeerOwner::Native([seat; 32]), "peer", sender)
        .unwrap();
    peers.readiness.host_frame = Some(10);
    peers.sessions.record_snapshot_sent(claim.seat, 10);
    peers
        .sessions
        .record_ready(claim.seat, claim.generation, 10, Some(10))
        .unwrap();
    peers.sessions.connect_sim_seat(claim.seat);
    (claim, receiver)
}

fn note() -> NetMsg {
    NetMsg::Note("queue test".into())
}

fn dispatch(
    context: &super::ServerContext,
    seat: u8,
    generation: u64,
    message: NetMsg,
    wire_bytes: usize,
) -> Result<(), super::PeerDispatchFailure> {
    super::dispatch_server_peer_message(context, PlayerId(seat), generation, message, wire_bytes)
}

#[test]
fn peer_message_budget_disconnects_only_the_flooding_seat() {
    let (context, events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(3);
    let (flood, _flood_wire) = ready_seat(&context, 1);
    let (quiet, _quiet_wire) = ready_seat(&context, 2);
    let mut result = Ok(());
    // Time may refill a few tokens while the loop runs; the cap is still
    // reached long before twice the budget can.
    for _ in 0..PEER_MESSAGE_BUDGET * 2 {
        result = dispatch(&context, flood.seat, flood.generation, note(), 1);
        if result.is_err() {
            break;
        }
    }
    match result.expect_err("the flooding seat exhausts its message budget") {
        super::PeerDispatchFailure::Protocol(MultiplayerError::PeerBudgetExceeded {
            seat,
            limit,
        }) => {
            assert_eq!(seat, PlayerId(flood.seat));
            assert_eq!(limit, PeerLimit::Messages);
        }
        other => panic!("unexpected failure {other:?}"),
    }
    assert!(!context.cancellation.load(super::Ordering::Acquire));
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, NetEvent::Fatal(_))),
        "a peer budget violation must not fail the host"
    );
    assert!(
        context.peers.lock().sessions.sender(&quiet.seat).is_some(),
        "another seat's writer is untouched"
    );
}

#[test]
fn peer_byte_budget_counts_the_declared_wire_length() {
    let (context, _events) = dispatch_test_context();
    let (claim, _wire) = ready_seat(&context, 1);
    let full = usize::try_from(PEER_BYTE_BUDGET).unwrap();
    dispatch(&context, claim.seat, claim.generation, note(), full).unwrap();
    match dispatch(&context, claim.seat, claim.generation, note(), full)
        .expect_err("a second full budget of bytes does not fit")
    {
        super::PeerDispatchFailure::Protocol(MultiplayerError::PeerBudgetExceeded {
            limit,
            ..
        }) => assert_eq!(limit, PeerLimit::Bytes),
        other => panic!("unexpected failure {other:?}"),
    }
}

#[test]
fn per_frame_input_cap_rejects_a_burst_from_one_seat() {
    let (context, events) = dispatch_test_context();
    let (claim, _wire) = ready_seat(&context, 1);
    let input = || NetMsg::Input {
        origin_frame: 10,
        command: super::PlayerCommand::Noop,
    };
    for _ in 0..MAX_INPUTS_PER_SEAT_FRAME {
        dispatch(&context, claim.seat, claim.generation, input(), 1).unwrap();
    }
    match dispatch(&context, claim.seat, claim.generation, input(), 1)
        .expect_err("one more input at the same target frame is refused")
    {
        super::PeerDispatchFailure::Protocol(MultiplayerError::PeerInputFrameCapExceeded {
            seat,
            frame,
        }) => {
            assert_eq!(seat, PlayerId(claim.seat));
            assert_eq!(frame, 10 + super::INPUT_DELAY_FRAMES);
        }
        other => panic!("unexpected failure {other:?}"),
    }
    assert!(!context.cancellation.load(super::Ordering::Acquire));
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, NetEvent::Fatal(_)))
    );
}

fn required_control(context: &super::ServerContext) -> NetMsg {
    NetMsg::ModalDecision(robin_engine::multiplayer::ModalDecision {
        instance: robin_engine::multiplayer::ModalInstanceId {
            session_id: context.session_id,
            opened_frame: 0,
            occurrence: 1,
        },
        kind: robin_engine::player_command::ModalKind::SherwoodReport,
        result: robin_engine::player_command::DialogResult::Completed,
        decision_frame: 0,
    })
}

#[test]
fn full_writer_queue_evicts_the_slow_peer_not_the_host() {
    let (context, events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(3);
    let (slow, _slow_wire) = ready_seat(&context, 1);
    let (fast, mut fast_wire) = ready_seat(&context, 2);
    let mut delivered = 0;
    for _ in 0..=PEER_WRITER_QUEUE_FRAMES {
        super::server_dispatch::broadcast_msg_required(&context, required_control(&context));
        while fast_wire.try_recv().is_ok() {
            delivered += 1;
        }
    }
    assert!(
        context.peers.lock().sessions.sender(&slow.seat).is_none(),
        "the overflowing peer is detached"
    );
    assert!(
        context.peers.lock().sessions.sender(&fast.seat).is_some(),
        "the draining peer keeps its writer"
    );
    assert_eq!(
        delivered,
        PEER_WRITER_QUEUE_FRAMES + 1,
        "every required message reached the healthy peer"
    );
    assert!(!context.cancellation.load(super::Ordering::Acquire));
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, NetEvent::Fatal(_)))
    );
    // The host's own event path still works after a peer was evicted.
    context
        .incoming_tx
        .send(NetEvent::Note("host still here".into()))
        .unwrap();
    assert!(matches!(
        events.try_recv(),
        Ok(NetEvent::Note(note)) if note == "host still here"
    ));
}

#[test]
fn diagnostic_overflow_is_dropped_without_eviction() {
    let (context, _events) = dispatch_test_context();
    let (claim, mut wire) = ready_seat(&context, 1);
    let cursor = || robin_engine::multiplayer::CursorWireState {
        map_x: 1.0,
        map_y: 2.0,
        sprite_id: 3,
    };
    for _ in 0..=PEER_WRITER_QUEUE_FRAMES {
        super::server_dispatch::broadcast_teammate_cursor(&context, PlayerId(1), cursor()).unwrap();
    }
    assert!(
        context.peers.lock().sessions.sender(&claim.seat).is_some(),
        "diagnostic overflow drops traffic, it does not evict"
    );
    assert_eq!(
        std::iter::from_fn(|| wire.try_recv().ok()).count(),
        PEER_WRITER_QUEUE_FRAMES,
        "the peer received exactly the frames that fit"
    );
}

#[test]
fn recoverable_overflow_forces_that_peer_to_reconnect() {
    let (context, events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(3);
    let (slow, _slow_wire) = ready_seat(&context, 1);
    let (fast, mut fast_wire) = ready_seat(&context, 2);
    let input = || super::PlayerInput::new(PlayerId::HOST, super::PlayerCommand::Noop);
    let mut seen = 0;
    for _ in 0..=PEER_WRITER_QUEUE_FRAMES {
        super::server_dispatch::broadcast_input(
            &context,
            10,
            10,
            10 + super::INPUT_DELAY_FRAMES,
            input(),
        )
        .unwrap();
        while fast_wire.try_recv().is_ok() {
            seen += 1;
        }
        // The host echo shares the bounded event queue; keep it drained so the
        // test measures the peer writer bound, not the event bound.
        while events.try_recv().is_ok() {}
    }
    assert_eq!(seen, PEER_WRITER_QUEUE_FRAMES + 1);
    assert!(
        context.peers.lock().sessions.sender(&slow.seat).is_none(),
        "a full recoverable queue forces that peer to reconnect"
    );
    assert!(context.peers.lock().sessions.sender(&fast.seat).is_some());
    assert!(!context.cancellation.load(super::Ordering::Acquire));
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, NetEvent::Fatal(_)))
    );
}

#[test]
fn incoming_overflow_ends_the_peer_that_caused_it() {
    let (context, events) = dispatch_test_context_with_incoming(1);
    let (claim, _wire) = ready_seat(&context, 1);
    super::publish_host_event(&context, NetEvent::Note("host".into()));
    let error = dispatch(
        &context,
        claim.seat,
        claim.generation,
        NetMsg::ModalProposal(robin_engine::multiplayer::ModalProposal {
            instance: robin_engine::multiplayer::ModalInstanceId {
                session_id: context.session_id,
                opened_frame: 0,
                occurrence: 1,
            },
            kind: robin_engine::player_command::ModalKind::PopupText { text_id: 1 },
            result: robin_engine::player_command::DialogResult::Completed,
            requested_frame: 0,
        }),
        0,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        super::PeerDispatchFailure::Protocol(MultiplayerError::EventQueueFull { .. })
    ));
    assert!(!context.cancellation.load(super::Ordering::Acquire));
    // The host's own event was not displaced by the peer's refused one.
    assert!(matches!(
        events.try_recv(),
        Ok(NetEvent::Note(note)) if note == "host"
    ));
}

#[test]
fn host_event_overflow_is_a_named_fatal() {
    let (context, _events) = dispatch_test_context_with_incoming(1);
    let mut shutdown = context.shutdown_tx.subscribe();
    context
        .incoming_tx
        .try_send(NetEvent::Note("fill".into()))
        .unwrap();
    super::server_dispatch::announce_begin_sim(&context, Some((10, 0, Vec::new())));
    assert!(context.cancellation.load(super::Ordering::Acquire));
    assert!(*shutdown.borrow_and_update());
}

#[tokio::test]
async fn commit_queue_overflow_evicts_the_peer_and_wakes_the_drain() {
    let (context, _events) = dispatch_test_context();
    // A real peer writer, filled to its frame cap so the commit frame cannot
    // be queued.
    let (writer, _wire) =
        super::super::peer_limits::test_writer(1, 1, PEER_WRITER_QUEUE_FRAMES, 1024 * 1024);
    for _ in 0..PEER_WRITER_QUEUE_FRAMES {
        writer.try_send(NetMsg::Note("fill".into())).unwrap();
    }
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: context.session_id,
        sequence: 1,
    };
    super::commit_snapshot_transition(&context, Some((id, vec![(1, writer)])));
    // The commit frame could not be queued; eviction - not a recorded success -
    // wakes the drain, so even an hour-long budget returns promptly.
    tokio::time::timeout(
        Duration::from_secs(1),
        super::await_commit_frame_drains(&context, Duration::from_secs(3600)),
    )
    .await
    .expect("the eviction wakes the bounded drain");
}

#[test]
fn peer_budget_is_released_with_its_seat() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([1; 32]);
    let (claim, _wire) = ready_seat(&context, 1);
    while dispatch(&context, claim.seat, claim.generation, note(), 1).is_ok() {}
    super::release_peer_session(&context, PlayerId(claim.seat), owner, claim.generation);
    assert!(
        context
            .peers
            .lock()
            .sessions
            .budget_mut(claim.seat)
            .is_none(),
        "the budget goes with the seat that owned it"
    );
    let (reclaimed, _wire) = super::prepare_peer_session(&context, owner, "again").unwrap();
    assert_eq!(reclaimed.seat, claim.seat);
    let mut admitted = 0;
    while dispatch(&context, reclaimed.seat, reclaimed.generation, note(), 1).is_ok() {
        admitted += 1;
    }
    assert!(
        admitted >= PEER_MESSAGE_BUDGET as usize,
        "a reclaimed seat starts with a full budget again, got {admitted}"
    );
}

/// Once a mission's snapshot transition is committed, its writers are detached
/// and the mission is leaving. A seat that reconnects into that window must be
/// refused, or it is admitted into a generation that can never run again (the
/// HQ exit raced a client's relaunch and installed the old mission's Welcome,
/// which the client then failed on when the replacement mission welcomed it).
#[test]
fn a_committed_transition_refuses_late_admission() {
    let (context, _events) = dispatch_test_context();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: context.session_id,
        sequence: 1,
    };
    {
        let mut peers = context.peers.lock();
        peers.transitions.begin(PendingSnapshotTransition {
            id,
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 3,
                save_bytes: vec![4, 5],
                state_hash: 0,
            },
            awaiting: HashSet::new(),
            answered: HashSet::new(),
            started_ms: 0,
            deadline_ms: u64::MAX,
        });
        assert!(
            take_committed_snapshot_transition(&mut peers).is_some(),
            "a transition with no awaiting seats commits immediately"
        );
    }
    let error = super::prepare_peer_session(&context, PeerOwner::Native([3; 32]), "late")
        .expect_err("a mission that committed its exit admits no new seats");
    assert!(
        error.to_string().contains("changing missions"),
        "unexpected refusal: {error}"
    );
}

/// HQ return (snapshot transition commit) must deliver a fresh BeginSim to the
/// host as well as the peer for the replacement mission. Regression: the
/// cached/fresh begin path delivered to peer writers but the host missed it,
/// leaving host host_waiting_for_begin while peer reached waiting_for_start.
#[test]
fn hq_return_replacement_mission_delivers_begin_sim_to_host_and_peer() {
    let (context, host_rx) = dispatch_test_context();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
        sequence: 9,
    };
    // Mission 1: one peer ready, host ready -> barrier releases.
    let (peer1_tx, mut peer1_rx) = writer_pair();
    {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer1", peer1_tx)
            .unwrap();
        peers.sessions.connect_sim_seat(1);
        peers.readiness.host_frame = Some(0);
        peers.sessions.record_snapshot_sent(1, 0);
        peers
            .sessions
            .record_ready(1, claim.generation, 0, None)
            .unwrap();
    }
    super::retry_begin_sim(&context);
    let host_begin1 = host_rx
        .try_recv()
        .expect("host must receive mission 1 BeginSim");
    assert!(matches!(host_begin1, NetEvent::BeginSim { frame: 0, .. }));
    let peer_begin1 = peer1_rx
        .try_recv()
        .expect("peer must receive mission 1 BeginSim");
    assert!(matches!(peer_begin1.msg, NetMsg::BeginSim { frame: 0, .. }));

    // HQ return / replacement mission: snapshot transition commits.
    {
        let mut peers = context.peers.lock();
        peers.transitions.begin(PendingSnapshotTransition {
            id,
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 7,
                save_bytes: vec![1, 2, 3],
                state_hash: 0,
            },
            awaiting: HashSet::from([1]),
            answered: HashSet::new(),
            started_ms: 0,
            deadline_ms: u64::MAX,
        });
        peers.transitions.acknowledge(PlayerId(1), id).unwrap();
        let committed = take_committed_snapshot_transition(&mut peers);
        assert!(committed.is_some(), "transition must be committed");
    }

    // Mission 2: peer reconnects with fresh writer and becomes ready.
    let (peer1_tx2, mut peer1_rx2) = writer_pair();
    let generation2 = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer1", peer1_tx2)
            .unwrap();
        peers.sessions.connect_sim_seat(1);
        peers.sessions.record_snapshot_sent(1, 0);
        claim.generation
    };
    // Host sends ReadyToSim for mission 2.
    {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(0);
    }
    // Peer sends ReadyToSim.
    super::dispatch_server_peer_message(
        &context,
        PlayerId(1),
        generation2,
        NetMsg::ReadyToSim { frame: 0 },
        0,
    )
    .unwrap();

    let host_begin2 = host_rx
        .try_recv()
        .expect("host must receive mission 2 BeginSim (asymmetry bug)");
    assert!(matches!(host_begin2, NetEvent::BeginSim { frame: 0, .. }));
    let peer_begin2 = peer1_rx2
        .try_recv()
        .expect("peer must receive mission 2 BeginSim");
    assert!(matches!(peer_begin2.msg, NetMsg::BeginSim { frame: 0, .. }));
}

/// D37: an `ActiveReplacement` seat (the H40 mid-campaign rejoin: guest
/// killed and relaunched before the host releases it, adopting the host's
/// frame-1 snapshot) never receives its `ConnectSeat` in the rejoined
/// generation. `claim_seat` preserves `sim_connected` across an active
/// reclaim, so `admit_provisional_sessions`
/// skips the returning seat and `publish_connect_seats` never re-runs;
/// the opening path replays snapshot and cached begin only. The host
/// engine applies `ConnectSeat` on its frame-2 tick while the guest's
/// adopted engine never does, so the seats' full state hashes first
/// disagree at the frame-25 boundary (`players.seat[1]` only; evidence
/// `case-H40-f89d7b012044`). The rejoined writer must receive the seat's
/// `ConnectSeat` broadcast input stamped after the snapshot frame it
/// adopts, so both engines apply the same connect.
///
/// The stamp is the seat's original target frame, not a fresh
/// `snapshot + INPUT_DELAY` one. A fresh stamp can straddle the next
/// multiple-of-25 hash boundary the host already crossed (host applies
/// at 25, joiner at 27) and desync there; the original target already
/// passed on the host, so the joiner's late-input path splices it into
/// the adopted journal and every boundary forward converges.
///
/// [`docs/DEFECTS.md` D37](../../../docs/DEFECTS.md) records the defect;
/// this regression names the admission order that loses the command.
#[test]
fn rejoined_seat_writer_receives_its_connect_after_the_snapshot_frame() {
    let (context, _events) = dispatch_test_context();
    context.frame_cursor.store(0, super::Ordering::Relaxed);
    let owner = PeerOwner::Native([37; 32]);
    // First incarnation: claimed and admitted at host cursor 0, so the
    // host broadcasts ConnectSeat with target frame 2 (0 + INPUT_DELAY).
    let (sender_a, mut wire_a) = writer_pair();
    let claim_a = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(0);
        peers.sessions.claim_seat(owner, "peer1", sender_a).unwrap()
    };
    super::connect_all_provisional_seats(&context);
    {
        let queued: Vec<_> = std::iter::from_fn(|| wire_a.try_recv().ok())
            .map(|frame| frame.msg)
            .collect();
        assert!(
            queued.iter().any(|message| matches!(
                message,
                NetMsg::BroadcastInput { target_frame: 2, input, .. }
                if matches!(input.command, robin_engine::player_command::PlayerCommand::ConnectSeat { player_id, .. } if player_id == PlayerId(claim_a.seat))
            )),
            "first incarnation must receive its ConnectSeat at frame 2: {queued:?}"
        );
    }
    // The guest process is killed and relaunched before the host's reader
    // releases the seat (H40 rejoin fault, host log `kind=ActiveReplacement`
    // generation 2): the same owner reclaims the still-active seat with a
    // fresh writer, inheriting `sim_connected`, so admission skips it. The
    // host snapshot the guest adopts is frame 1 (taken before the host's
    // frame-2 tick applied the connect).
    *context.initial_snapshot.lock().unwrap() = Some(InitialSnapshotData {
        frame: 1,
        engine_bytes: vec![1, 2, 3],
        state_hash: 0,
    });
    context.frame_cursor.store(1, super::Ordering::Relaxed);
    let (claim_b, mut wire_b) = super::prepare_peer_session(&context, owner, "peer1").unwrap();
    assert_eq!(claim_b.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim_b.seat, claim_a.seat);
    let queued: Vec<_> = std::iter::from_fn(|| wire_b.try_recv().ok())
        .map(|frame| frame.msg)
        .collect();
    assert!(
        queued.iter().any(|message| matches!(
            message,
            NetMsg::BroadcastInput { target_frame, input, .. }
            if *target_frame > 1
                && matches!(input.command, robin_engine::player_command::PlayerCommand::ConnectSeat { player_id, .. } if player_id == PlayerId(claim_b.seat))
        )),
        "rejoined seat must receive its ConnectSeat stamped after the adopted snapshot frame 1: {queued:?}"
    );
}

/// D37 boundary straddle: the host applied the seat's `ConnectSeat` at
/// frame 25, a multiple-of-25 hash boundary. The rejoined writer adopts
/// a frame-24 snapshot (captured before that application) and returns
/// at host cursor 23. A resend stamped at `snapshot + INPUT_DELAY`
/// (frame 26) or anywhere past the boundary would leave the joiner's
/// pre-tick-25 state missing the connect the host hashed at 25, so the
/// frame-25 comparison desyncs before the resend ever lands. The only
/// stamp that keeps every boundary converged is the seat's original
/// target frame (25): the joiner's late-input splice replays it into
/// the adopted journal at its original slot, so the pre-tick-25 states
/// agree. The host and the original incarnation must not receive a
/// second connect.
#[test]
fn rejoined_connect_resend_keeps_the_straddled_hash_boundary_converged() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([38; 32]);
    // First incarnation admitted at host cursor 23: the host broadcasts
    // ConnectSeat with target frame 25 (23 + INPUT_DELAY), which is
    // itself a state-hash boundary.
    context.frame_cursor.store(23, super::Ordering::Relaxed);
    let (sender_a, mut wire_a) = writer_pair();
    let claim_a = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(23);
        peers.sessions.claim_seat(owner, "peer1", sender_a).unwrap()
    };
    super::connect_all_provisional_seats(&context);
    {
        let queued: Vec<_> = std::iter::from_fn(|| wire_a.try_recv().ok())
            .map(|frame| frame.msg)
            .collect();
        assert!(
            queued.iter().any(|message| matches!(
                message,
                NetMsg::BroadcastInput { target_frame: 25, input, .. }
                if matches!(input.command, robin_engine::player_command::PlayerCommand::ConnectSeat { player_id, .. } if player_id == PlayerId(claim_a.seat))
            )),
            "first incarnation must receive its ConnectSeat at the boundary frame 25: {queued:?}"
        );
    }
    // Relaunched before the seat was released: adopts the frame-24
    // snapshot (taken before the host's frame-25 tick applied the
    // connect) while the host cursor is still 23 in this fixture's
    // clock terms, so the resend would be stamped past the boundary
    // under any snapshot-relative rule.
    *context.initial_snapshot.lock().unwrap() = Some(InitialSnapshotData {
        frame: 24,
        engine_bytes: vec![1, 2, 3],
        state_hash: 0,
    });
    let (claim_b, mut wire_b) = super::prepare_peer_session(&context, owner, "peer1").unwrap();
    assert_eq!(claim_b.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim_b.seat, claim_a.seat);
    let queued: Vec<_> = std::iter::from_fn(|| wire_b.try_recv().ok())
        .map(|frame| frame.msg)
        .collect();
    let connects: Vec<_> = queued
        .iter()
        .filter_map(|message| match message {
            NetMsg::BroadcastInput {
                target_frame, input, ..
            } if matches!(input.command, robin_engine::player_command::PlayerCommand::ConnectSeat { player_id, .. } if player_id == PlayerId(claim_b.seat)) => {
                Some(*target_frame)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        connects,
        vec![25],
        "rejoined seat must receive exactly its original ConnectSeat at the boundary frame 25 \
         (a snapshot-relative stamp at 26 would straddle the frame-25 hash): {queued:?}"
    );
}
