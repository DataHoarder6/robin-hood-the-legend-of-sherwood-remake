//! Native server transport tests: peer dispatch, transition trackers, seat
//! ownership, and real-iroh host sessions.
use super::{
    HostSessionContinuation, PeerOwner, PendingSnapshotTransition, SeatClaimKind, ServerPeers,
    connect_client_with_key, connect_client_with_key_and_ticket,
    retain_transition_peer_for_reconnect, start_server_with_key,
    take_committed_snapshot_transition, validate_peer_command_authority,
    validate_server_gameplay_outbound, validate_server_gameplay_wire_msg,
};
use crate::multiplayer::{ServerChannels, ServerConfig};
use robin_engine::multiplayer::{
    BrowserPeerAuth, NetEvent, NetMsg, NetOutbound, browser_seat_proof_message,
};
use robin_engine::player_command::PlayerId;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::unbounded_channel;

mod soak_tier1;

// No socket/runtime is needed: tests drive the exact synchronous dispatcher
// called by run_server_peer_reader after bounded frame decoding.
fn dispatch_test_context() -> (super::ServerContext, Receiver<NetEvent>) {
    let campaign = super::MultiplayerCampaignSession::default();
    let (incoming_tx, incoming_rx) = channel();
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let context = super::ServerContext {
        host_left: super::AtomicBool::new(false),
        connections: super::Mutex::new(std::collections::HashMap::new()),
        admission_semaphore: Arc::new(tokio::sync::Semaphore::new(
            super::super::admission_permits_for(2),
        )),
        admissions_in_flight: Arc::new(super::Mutex::new(HashSet::new())),
        commit_drain: super::Mutex::new(None),
        _campaign_lease: campaign.reserve_server().unwrap(),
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
        invite_required: false,
        relay_url: super::Mutex::new(None),
        speech_timing_locale: None,
        frame_cursor: Arc::new(AtomicU32::new(10)),
        initial_snapshot: Arc::new(StdMutex::new(None)),
        initial_snapshot_signal: Default::default(),
        assets_digest: Arc::new(StdMutex::new(None)),
        session_seats: Default::default(),
        content: None,
        cancellation: Arc::new(super::AtomicBool::new(false)),
        shutdown_tx,
        started: Instant::now(),
    };
    (context, incoming_rx)
}

#[test]
fn invite_required_rejects_bare_native_hello_fresh_seat() {
    let (mut context, _events) = dispatch_test_context();
    context.invite_required = true;
    let remote_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let error = super::authenticate_peer(&context, remote_id, None)
        .expect_err("an invite-required host must refuse a fresh bare native seat");
    assert!(
        error.to_string().contains("invitation"),
        "typed rejection names the invitation requirement: {error}"
    );
}

#[test]
fn invite_required_rejects_bare_hello_after_parked_expiry() {
    let (mut context, _events) = dispatch_test_context();
    context.invite_required = true;
    let remote_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let owner = PeerOwner::Native(*remote_id.as_bytes());
    let (sender, _receiver) = unbounded_channel();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "peer", sender)
        .unwrap();
    // Parked longer than the TTL ago: the reservation no longer makes this
    // owner known, even before the watchdog sweep runs.
    assert_eq!(
        context.peers.lock().sessions.release_seat_if_owner_at(
            claim.seat,
            owner,
            claim.generation,
            -900_000 - 1,
        ),
        Some(false)
    );
    let error = super::authenticate_peer(&context, remote_id, None)
        .expect_err("an expired reservation is not a known-owner reconnect");
    assert!(error.to_string().contains("invitation"), "{error}");
}

#[test]
fn invite_required_allows_known_owner_reconnect() {
    let (mut context, _events) = dispatch_test_context();
    context.invite_required = true;
    let remote_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let owner = PeerOwner::Native(*remote_id.as_bytes());
    let (sender, _receiver) = unbounded_channel();
    let claim = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "peer", sender)
        .unwrap();
    assert_eq!(
        context.peers.lock().sessions.release_seat_if_owner_at(
            claim.seat,
            owner,
            claim.generation,
            0,
        ),
        Some(false)
    );
    assert_eq!(
        super::authenticate_peer(&context, remote_id, None).unwrap(),
        owner,
        "a parked known owner reclaims without presenting a ticket again"
    );
}

#[test]
fn invite_required_allows_valid_ticket_native_join() {
    let (mut context, _events) = dispatch_test_context();
    context.invite_required = true;
    let host_key = iroh::SecretKey::from_bytes(&[9; 32]);
    let native_key = iroh::SecretKey::from_bytes(&[7; 32]);
    let remote_id = native_key.public();
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ticket = crate::multiplayer::join_ticket::BrowserJoinTicket::issue(
        &host_key,
        &iroh::EndpointAddr::from(host_key.public())
            .with_relay_url("https://relay.example.invalid/".parse().unwrap()),
        context.session_id.0,
        now_s,
        crate::multiplayer::join_ticket::BrowserJoinTicketContent {
            content_edition: crate::multiplayer::join_ticket::BrowserContentEdition::Demo,
            content_identity_sha256: "0123456789abcdef".repeat(4),
            mission_id: "Dem_Lei_MP".to_string(),
            mission_profile_id: None,
            expected_players: 2,
        },
        crate::multiplayer::join_ticket::InvitationLifetime::Timed,
    )
    .unwrap();
    let message = browser_seat_proof_message(
        context.session_id.0,
        *context.host_endpoint_id.as_bytes(),
        *remote_id.as_bytes(),
    );
    let auth = BrowserPeerAuth {
        join_code: ticket.encode(),
        durable_public_key: *remote_id.as_bytes(),
        signature: native_key.sign(&message).to_bytes().to_vec(),
    };
    assert_eq!(
        super::authenticate_peer(&context, remote_id, Some(&auth)).unwrap(),
        PeerOwner::Native(*remote_id.as_bytes()),
        "a native ticket proof binds to the QUIC-authenticated native owner"
    );
}

#[test]
fn open_mode_allows_bare_native_hello() {
    let (context, _events) = dispatch_test_context();
    assert!(!context.invite_required);
    let remote_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    assert_eq!(
        super::authenticate_peer(&context, remote_id, None).unwrap(),
        PeerOwner::Native(*remote_id.as_bytes())
    );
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
            let (sender, receiver) = unbounded_channel();
            let mut peers = context.peers.lock();
            let claim = peers
                .sessions
                .claim_seat(PeerOwner::Native([peer; 32]), "peer", sender)
                .unwrap();
            peers.readiness.host_frame = Some(10);
            peers
                .sessions
                .record_ready(claim.seat, claim.generation, 10)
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
            while let Ok(message) = receiver.try_recv() {
                let NetEvent::Input {
                    target_frame,
                    input,
                    ..
                } = crate::multiplayer::client_gameplay::decode(message).unwrap()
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
        let (sender, mut old_wire) = unbounded_channel();
        let first = context
            .peers
            .lock()
            .sessions
            .claim_seat(owner, "first", sender)
            .unwrap();
        let (replacement_sender, mut replacement_wire) = unbounded_channel();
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
    let (sender, mut wire) = unbounded_channel();
    let claim = {
        let mut peers = context.peers.lock();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer", sender)
            .unwrap();
        peers.sessions.connect_sim_seat(claim.seat);
        peers.readiness.host_frame = Some(10);
        claim
    };
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::ReadyToSim { frame: 12 },
    )
    .unwrap();
    assert!(matches!(
        events.try_recv().unwrap(),
        NetEvent::BeginSim { frame: 12, .. }
    ));
    assert!(matches!(
        wire.try_recv().unwrap(),
        super::NetMsg::BeginSim { frame: 12, .. }
    ));
    assert_eq!(
        context.peers.lock().sessions.ready_frame(claim.seat),
        Some(12)
    );
    super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::Input {
            origin_frame: 10,
            command: super::PlayerCommand::Noop,
        },
    )
    .unwrap();
    assert!(
        matches!(events.try_recv().unwrap(), NetEvent::Input { input, .. } if input.player_id == PlayerId(1))
    );
    assert!(matches!(
        wire.try_recv().unwrap(),
        super::NetMsg::BroadcastInput { .. }
    ));
}

#[test]
fn prepared_transition_suppresses_new_and_cached_simulation_barriers() {
    let (context, events) = dispatch_test_context();
    let (sender, mut wire) = unbounded_channel();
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
        peers.transitions.begin(PendingSnapshotTransition {
            id: robin_engine::multiplayer::SnapshotTransitionId {
                session_id: context.session_id,
                sequence: 1,
            },
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 7,
                save_bytes: vec![1],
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
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([21; 32]);
    let (old_writer, _old_rx) = unbounded_channel();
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
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((54, vec![1, 2, 3]));
    *context
        .assets_digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some([3; 32]);

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer", false).unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::Reconnect);

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|message| match message {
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
}

/// D26 fix round 1: an `ActiveReplacement` claim replaces the writer of a
/// seat that is still `sim_connected`. `admit_provisional_sessions` skips such
/// a seat, so `finish_seat_connections` cannot send it a begin and the opening
/// path is its only authority; without it the replacement receives `Welcome`
/// + `InitialSnapshot` but no `BeginSim` and cannot leave
/// `PeerWaitingForBegin`. An evicted owner reclaims with the same claim kind
/// but `sim_connected == false`; that case is covered by the next test.
#[test]
fn active_replacement_queues_cached_begin_from_the_opening_path() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([22; 32]);
    let (first_writer, _first_rx) = unbounded_channel();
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
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((54, vec![1, 2, 3]));
    *context
        .assets_digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some([3; 32]);

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer", false).unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim.seat, first.seat, "the live seat is replaced in place");
    assert_ne!(
        claim.generation, first.generation,
        "the replacement owns a new stream generation"
    );
    assert!(context.peers.lock().sessions.is_sim_connected(&claim.seat));

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|message| match message {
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
    let (first_writer, _first_rx) = unbounded_channel();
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
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((54, vec![1, 2, 3]));
    *context
        .assets_digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some([3; 32]);

    let before = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    let (claim, mut writer) = super::prepare_peer_session(&context, owner, "peer", false).unwrap();
    let after = crate::multiplayer::clock::try_current_epoch_ms().unwrap();
    assert_eq!(claim.kind, super::SeatClaimKind::ActiveReplacement);
    assert_eq!(claim.seat, first.seat);

    let begins = std::iter::from_fn(|| writer.try_recv().ok())
        .filter_map(|message| match message {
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

/// Tier-2 late-joiner defect: seat 1's `ConnectSeat` is broadcast when seat 1
/// is admitted, before seat 2 has even claimed its seat. Seat 2's opening
/// must replay that earlier connect with its ORIGINAL stamp, ahead of its
/// own live connect and its `BeginSim`, or seat 2's journal diverges from
/// the host/seat-1 journal at the first hash comparison. The replay is
/// directed at the joiner only: the incumbent must never receive a second
/// copy.
#[test]
fn late_joiner_opening_replays_prior_connect_seat_with_original_stamp_before_begin_sim() {
    let (context, _events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(3);
    context.frame_cursor.store(1, super::Ordering::Relaxed);
    let (sender1, mut wire1) = unbounded_channel();
    let claim1 = {
        let mut peers = context.peers.lock();
        peers.readiness.host_frame = Some(1);
        peers
            .sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer", sender1)
            .unwrap()
    };
    assert_eq!(claim1.seat, 1);
    super::connect_all_provisional_seats(&context);
    let mut incumbent_wire = std::iter::from_fn(|| wire1.try_recv().ok()).collect::<Vec<_>>();
    // The stamp seat 1 (and the host) applied seat 1's connect at: server
    // frame 1, target frame 1 + INPUT_DELAY_FRAMES.
    let (stamp_server, stamp_origin, stamp_target) = match incumbent_wire.first() {
        Some(NetMsg::BroadcastInput {
            server_frame,
            origin_frame,
            target_frame,
            input,
        }) => {
            assert!(
                matches!(
                    &input.command,
                    robin_engine::player_command::PlayerCommand::ConnectSeat {
                        player_id,
                        ..
                    } if player_id.0 == 1
                ),
                "seat 1 admission broadcasts its own ConnectSeat first: {incumbent_wire:?}"
            );
            (*server_frame, *origin_frame, *target_frame)
        }
        other => panic!("seat 1 admission must broadcast its ConnectSeat, got {other:?}"),
    };

    // A frame-0 opening snapshot: every connect stamped at target 3 is
    // still in the joiner's future, so the history replay applies.
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((0, vec![1, 2, 3]));
    *context
        .assets_digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some([3; 32]);
    let (claim2, mut wire2) =
        super::prepare_peer_session(&context, PeerOwner::Native([2; 32]), "peer2", false).unwrap();
    assert_eq!(claim2.seat, 2, "the late joiner takes the next seat");
    {
        let mut peers = context.peers.lock();
        peers
            .sessions
            .record_ready(claim1.seat, claim1.generation, 0)
            .unwrap();
        peers
            .sessions
            .record_ready(claim2.seat, claim2.generation, 0)
            .unwrap();
    }
    super::retry_begin_sim(&context);

    let joiner_wire = std::iter::from_fn(|| wire2.try_recv().ok()).collect::<Vec<_>>();
    incumbent_wire.extend(std::iter::from_fn(|| wire1.try_recv().ok()));
    let connect_index = |messages: &[NetMsg], seat: u8| {
        messages.iter().position(|message| {
            matches!(
                message,
                NetMsg::BroadcastInput { input, .. }
                    if matches!(
                        &input.command,
                        robin_engine::player_command::PlayerCommand::ConnectSeat {
                            player_id,
                            ..
                        } if player_id.0 == seat
                    )
            )
        })
    };
    let welcome = joiner_wire
        .iter()
        .position(|message| matches!(message, NetMsg::Welcome { .. }))
        .expect("opening queues Welcome to the joiner");
    let replayed_seat1 = connect_index(&joiner_wire, 1).unwrap_or_else(|| {
        panic!(
            "late joiner must receive seat 1's ConnectSeat replayed in its opening; \
             joiner wire was {joiner_wire:?}"
        )
    });
    let live_own = connect_index(&joiner_wire, 2)
        .expect("the joiner's own connect is published live after its opening");
    let begin = joiner_wire
        .iter()
        .position(|message| matches!(message, NetMsg::BeginSim { .. }))
        .expect("the ready barrier releases BeginSim to the joiner");
    assert!(
        welcome < replayed_seat1 && replayed_seat1 < live_own && live_own < begin,
        "opening order must be Welcome -> replayed ConnectSeat(seat 1) -> \
         live ConnectSeat(seat 2) -> BeginSim; joiner wire indices \
         welcome={welcome} replay={replayed_seat1} own={live_own} begin={begin}: {joiner_wire:?}"
    );
    match &joiner_wire[replayed_seat1] {
        NetMsg::BroadcastInput {
            server_frame,
            origin_frame,
            target_frame,
            input,
        } => {
            assert_eq!(
                (*server_frame, *origin_frame, *target_frame),
                (stamp_server, stamp_origin, stamp_target),
                "the replayed connect keeps its original stamps, not join-time stamps"
            );
            assert!(
                matches!(
                    &input.command,
                    robin_engine::player_command::PlayerCommand::ConnectSeat {
                        player_id,
                        nickname,
                    } if player_id.0 == 1 && nickname == "peer"
                ),
                "the replayed connect names seat 1 with its admitted nickname: {input:?}"
            );
        }
        other => panic!("replayed seat-1 connect must be a BroadcastInput, got {other:?}"),
    }
    let incumbent_seat1_connects = incumbent_wire
        .iter()
        .filter(|message| {
            matches!(
                message,
                NetMsg::BroadcastInput { input, .. }
                    if matches!(
                        &input.command,
                        robin_engine::player_command::PlayerCommand::ConnectSeat {
                            player_id,
                            ..
                        } if player_id.0 == 1
                    )
            )
        })
        .count();
    assert_eq!(
        incumbent_seat1_connects, 1,
        "the joiner-only replay must not duplicate seat 1's connect for incumbents: \
         {incumbent_wire:?}"
    );
}

/// The replay selector's guards: the snapshot floor keeps already-reflected
/// connects out (a sub-horizon replay would force a reconnect loop), the
/// joiner's own connect is skipped only when the following admission will
/// publish it live, each seat replays only its newest connect, and a
/// pending snapshot transition suppresses the replay like it suppresses
/// the cached `BeginSim`.
#[test]
fn connect_seat_replay_respects_snapshot_floor_latest_per_seat_and_transition() {
    use robin_engine::player_command::{PlayerCommand, PlayerInput};
    let connect = |seat: u8, target_frame: u32| super::PublishedConnectSeat {
        seat,
        server_frame: target_frame - 2,
        origin_frame: target_frame - 2,
        target_frame,
        input: PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::ConnectSeat {
                player_id: PlayerId(seat),
                nickname: format!("seat{seat}"),
            },
        ),
    };
    let seats_and_targets = |replay: &[super::PublishedConnectSeat]| {
        replay
            .iter()
            .map(|published| (published.seat, published.target_frame))
            .collect::<Vec<_>>()
    };
    let mut peers = ServerPeers::new(3);
    peers.record_connect_seat(connect(1, 3));
    peers.record_connect_seat(connect(2, 3));
    // Seat 1 reconnects much later: only this newest connect may replay.
    peers.record_connect_seat(connect(1, 42));

    assert_eq!(
        seats_and_targets(&peers.connect_seat_replay(2, Some(0), true)),
        vec![(1, 42)],
        "a fresh/reconnecting joiner's own connect is published live after the \
         opening, so the replay carries only the other seats' latest connects"
    );
    assert_eq!(
        seats_and_targets(&peers.connect_seat_replay(2, Some(0), false)),
        vec![(2, 3), (1, 42)],
        "a joiner whose seat is already simulation-connected is never \
         republished, so its own connect replays too, in stamp order"
    );
    assert_eq!(
        seats_and_targets(&peers.connect_seat_replay(2, Some(42), false)),
        vec![(1, 42)],
        "the snapshot floor is inclusive: a connect at the snapshot frame is \
         not yet reflected in the adopted engine and must still replay"
    );
    assert!(
        peers.connect_seat_replay(2, Some(43), false).is_empty(),
        "connects before the snapshot frame are already in the adopted \
         snapshot; replaying them would land below the rewind horizon"
    );
    assert_eq!(
        seats_and_targets(&peers.connect_seat_replay(2, None, true)),
        vec![(1, 42)],
        "with no opening snapshot the local engine starts at frame 0, so \
         every published connect is still in the joiner's future"
    );

    peers.transitions.begin(PendingSnapshotTransition {
        id: robin_engine::multiplayer::SnapshotTransitionId {
            session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
            sequence: 1,
        },
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 7,
            save_bytes: vec![1],
        },
        awaiting: HashSet::from([1]),
        answered: HashSet::new(),
        started_ms: 0,
        deadline_ms: u64::MAX,
    });
    assert!(
        peers.connect_seat_replay(2, Some(0), false).is_empty(),
        "a pending snapshot transition suppresses the replay, exactly like \
         the cached BeginSim in the same opening"
    );
}

/// An opening snapshot must carry the host's sealed assets digest. With a
/// cached snapshot but no seal, the opening fails loudly and the claimed
/// seat is released rather than left held by a peer that never got in.
#[test]
fn opening_snapshot_without_sealed_assets_digest_is_refused_and_seat_released() {
    let (context, _events) = dispatch_test_context();
    let owner = PeerOwner::Native([24; 32]);
    *context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((54, vec![1, 2, 3]));
    // The assets_digest slot deliberately stays unsealed (`None`).

    let error = super::prepare_peer_session(&context, owner, "peer", false)
        .expect_err("unsealed opening snapshot must fail");
    assert!(
        error
            .to_string()
            .contains("has not sealed its level assets digest"),
        "unexpected refusal: {error}"
    );
    // The refusal releases the claimed writer (the seat stays parked for
    // an authenticated reconnect, per the existing release semantics);
    // nothing may remain connected in simulation for this owner.
    let peers = context.peers.lock();
    let seat = peers
        .sessions
        .owner_seat(owner)
        .expect("parked owner reservation is retained for reconnect");
    assert!(
        peers.sessions.sender(&seat).is_none(),
        "refused opening must detach the claimed writer"
    );
    assert!(
        !peers.sessions.is_sim_connected(&seat),
        "refused opening must not connect the seat into simulation"
    );
}

#[test]
fn current_snapshot_ack_commits_once_and_detaches_authority() {
    let (context, events) = dispatch_test_context();
    let (sender, mut wire) = unbounded_channel();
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
    )
    .unwrap();
    assert!(
        matches!(wire.try_recv().unwrap(), super::NetMsg::CommitSnapshotTransition { id: actual } if actual == id)
    );
    assert!(
        matches!(events.try_recv().unwrap(), NetEvent::CommitSnapshotTransition { id: actual } if actual == id)
    );
    let error = super::dispatch_server_peer_message(
        &context,
        PlayerId(claim.seat),
        claim.generation,
        super::NetMsg::SnapshotTransitionReady { id },
    )
    .unwrap_err();
    assert!(error.to_string().contains("detached writer"));
    assert!(events.try_recv().is_err());
}

#[test]
fn ready_barrier_requires_attached_connected_quorum_and_ignores_non_sim_ready_values() {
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
    // Semantics change: a non-sim-connected seat's ready value (25) no
    // longer contributes to the release frame. Only admitted seats hold
    // snapshot authority, so the begin frame is the admitted peer's 20 --
    // a provisional seat can no longer move it with a peer-supplied value.
    assert_eq!(
        barrier.candidate(3, 2, [(true, true, Some(20)), (false, true, Some(25))]),
        ReadyDecision::Begin(20)
    );
    barrier.commit(20, 100);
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
    // The forced release uses the frames that did arrive, ignoring quorum.
    assert_eq!(
        barrier.forced_frame([(true, true, Some(20)), (true, true, None)]),
        Some(20)
    );
}

#[test]
fn superseded_reader_teardown_cannot_connect_or_admit_successor() {
    let (context, events) = dispatch_test_context();
    let owner = PeerOwner::Native([1; 32]);
    let (sender, _old_wire) = unbounded_channel();
    let first = context
        .peers
        .lock()
        .sessions
        .claim_seat(owner, "old", sender)
        .unwrap();
    let (sender, mut next_wire) = unbounded_channel();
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
        let (sender, mut wire) = unbounded_channel();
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
                delivered.push(message);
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
                    .send(NetMsg::ReconnectRequired {
                        reason: "test terminal reconnect".into(),
                    })
                    .unwrap();
                match mode {
                    "reconnect" => {
                        peers.sessions.detach_writer(&claim.seat).unwrap();
                    }
                    "replacement" => {
                        let (sender, _replacement_wire) = unbounded_channel();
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
    let (tx1, mut rx1) = unbounded_channel();
    let (tx2, mut rx2) = unbounded_channel();
    // The host committed: queues are detached with a queued commit frame, but
    // the runtime has not closed the endpoint yet.
    super::commit_snapshot_transition(&context, Some((id, vec![(1, tx1), (2, tx2)])));
    assert!(matches!(
        rx1.try_recv(),
        Ok(super::NetMsg::CommitSnapshotTransition { .. })
    ));
    assert!(matches!(
        rx2.try_recv(),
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

/// A detached peer whose writer queue closed before the commit fan-out
/// must not panic the pump or strand the peers and host behind it: the
/// closed seat is skipped (it resyncs via the continuation) and every
/// remaining send — peer and host — still happens exactly once.
#[test]
fn closed_writer_at_commit_detaches_only_that_peer() {
    let (context, events) = dispatch_test_context();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: context.session_id,
        sequence: 1,
    };
    let (tx1, rx1) = unbounded_channel();
    drop(rx1);
    let (tx2, mut rx2) = unbounded_channel();
    super::commit_snapshot_transition(&context, Some((id, vec![(1, tx1), (2, tx2)])));
    assert!(
        matches!(
            rx2.try_recv(),
            Ok(super::NetMsg::CommitSnapshotTransition { id: got }) if got == id
        ),
        "the live peer still receives its commit"
    );
    assert!(
        rx2.try_recv().is_err(),
        "the live peer receives exactly one commit"
    );
    assert!(
        matches!(
            events.try_recv(),
            Ok(NetEvent::CommitSnapshotTransition { id: got }) if got == id
        ),
        "the host still receives its commit"
    );
    assert!(
        matches!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "the host receives exactly one commit and no Fatal"
    );
    assert!(
        !context.cancellation.load(super::Ordering::Acquire),
        "a closed detached writer must not fail the server"
    );
}

/// Required fan-out past a closed first writer: every live peer still
/// receives the control, only the closed generation is detached, and
/// the session does not fail.
#[test]
fn required_broadcast_continues_past_closed_writer() {
    use robin_engine::multiplayer::{ModalDecision, ModalInstanceId};
    use robin_engine::player_command::{DialogResult, ModalKind};
    let (context, events) = dispatch_test_context();
    *context.peers.lock() = ServerPeers::new(4);
    let (tx1, rx1) = unbounded_channel();
    context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([1; 32]), "closed", tx1)
        .unwrap();
    drop(rx1);
    let (tx2, mut rx2) = unbounded_channel();
    context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([2; 32]), "live2", tx2)
        .unwrap();
    let (tx3, mut rx3) = unbounded_channel();
    context
        .peers
        .lock()
        .sessions
        .claim_seat(PeerOwner::Native([3; 32]), "live3", tx3)
        .unwrap();
    let message = NetMsg::ModalDecision(ModalDecision {
        instance: ModalInstanceId {
            session_id: context.session_id,
            opened_frame: 10,
            occurrence: 1,
        },
        kind: ModalKind::PopupText { text_id: 17 },
        result: DialogResult::Completed,
        decision_frame: 10,
    });
    assert!(
        super::super::server_dispatch::broadcast_msg_required(&context, message.clone()).is_ok(),
        "one closed writer must not fail the required broadcast"
    );
    for receiver in [&mut rx2, &mut rx3] {
        assert!(matches!(
            receiver.try_recv(),
            Ok(NetMsg::ModalDecision(decision))
                if decision.instance.session_id == context.session_id
                    && decision.instance.opened_frame == 10
                    && decision.instance.occurrence == 1
                    && decision.kind == ModalKind::PopupText { text_id: 17 }
                    && decision.result == DialogResult::Completed
                    && decision.decision_frame == 10
        ));
        assert!(
            receiver.try_recv().is_err(),
            "exactly one copy per live peer"
        );
    }
    {
        let peers = context.peers.lock();
        assert!(
            peers.sessions.sender(&1).is_none(),
            "the closed generation is detached"
        );
        assert!(peers.sessions.sender(&2).is_some());
        assert!(peers.sessions.sender(&3).is_some());
    }
    assert!(
        matches!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "no Fatal reached the host event channel"
    );
    assert!(!context.cancellation.load(super::Ordering::Acquire));
}

#[tokio::test]
async fn commit_drain_deadline_releases_a_peer_that_never_writes() {
    let (context, _events) = dispatch_test_context();
    let (tx, _rx) = unbounded_channel();
    *context.commit_drain.lock() = Some(super::CommitDrain {
        senders: vec![(1, tx)],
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
    let (tx, rx) = unbounded_channel();
    *context.commit_drain.lock() = Some(super::CommitDrain {
        senders: vec![(1, tx)],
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
    let (sender, mut receiver) = unbounded_channel();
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
    let (replacement, _replacement_rx) = unbounded_channel();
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
    };
    let large = SnapshotTransitionPayload::Save {
        mission_id: 1,
        save_bytes: vec![0; 300_000],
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

fn claim_test_seat(
    peers: &mut ServerPeers,
    seat: u8,
    sender: tokio::sync::mpsc::UnboundedSender<robin_engine::multiplayer::NetMsg>,
) {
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
            possession_proof: [0; 32],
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
        parked_age_ms: std::collections::HashMap::new(),
        invite_required: false,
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
        parked_age_ms: std::collections::HashMap::new(),
        invite_required: false,
        relay_url: None,
    };
    let mut peers = ServerPeers::from_continuation(&continuation);

    let (browser_tx, _browser_rx) = unbounded_channel();
    let browser_claim = peers
        .sessions
        .claim_seat(browser, "renamed browser", browser_tx)
        .unwrap();
    let (native_tx, _native_rx) = unbounded_channel();
    let native_claim = peers
        .sessions
        .claim_seat(native, "renamed native", native_tx)
        .unwrap();

    assert_eq!(browser_claim.seat, 1);
    assert_eq!(browser_claim.kind, SeatClaimKind::Reconnect);
    assert_eq!(native_claim.seat, 2);
    assert_eq!(native_claim.kind, SeatClaimKind::Reconnect);
    let (intruder_tx, _intruder_rx) = unbounded_channel();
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
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        claim_test_seat(&mut peers, seat, sender);
    }
    peers.transitions.begin(PendingSnapshotTransition {
        id,
        payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
            mission_id: 7,
            save_bytes: vec![1, 2, 3],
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
    let (first_tx, _first_rx) = unbounded_channel();
    let first = peers.sessions.claim_seat(owner, "Robin", first_tx).unwrap();
    let seat = first.seat;
    let generation = first.generation;
    assert_eq!(seat, 1);
    assert_eq!(first.kind, SeatClaimKind::Fresh);
    assert!(peers.sessions.connect_sim_seat(seat));

    let (replacement_tx, _replacement_rx) = unbounded_channel();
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
    let (other_tx, _other_rx) = unbounded_channel();
    let other_claim = peers
        .sessions
        .claim_seat(other, "Robin renamed", other_tx)
        .unwrap();
    let other_seat = other_claim.seat;
    assert_eq!(
        other_seat, 2,
        "a matching nickname grants no seat authority"
    );

    let (rejoin_tx, _rejoin_rx) = unbounded_channel();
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
    let (server_in_tx, server_in_rx) = channel();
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
            initial_snapshot: Arc::new(StdMutex::new(None)),
            initial_snapshot_signal: Default::default(),
            assets_digest: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start real iroh host");
    let (client_in_tx, client_in_rx) = channel();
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
fn native_ticket_client_joins_real_iroh_host() {
    let (server_in_tx, _server_in_rx) = channel();
    let (_server_out_tx, server_out_rx) = channel();
    let host_key = iroh::SecretKey::generate();
    let mut server = start_server_with_key(
        host_key.clone(),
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
            incoming_tx: server_in_tx,
            outgoing_rx: server_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            initial_snapshot_signal: Default::default(),
            assets_digest: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start real iroh host");
    // The ticket is issued for this server's exact session after startup;
    // the native client signs its seat proof with its transport key. The
    // synthetic relay route only satisfies ticket issuance in this
    // relay-less test endpoint; admission binds host, session and proof.
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ticket = crate::multiplayer::join_ticket::BrowserJoinTicket::issue(
        &host_key,
        &iroh::EndpointAddr::from(server.endpoint_id())
            .with_relay_url("https://relay.example.invalid/".parse().unwrap()),
        server.session_id().0,
        now_s,
        crate::multiplayer::join_ticket::BrowserJoinTicketContent {
            content_edition: crate::multiplayer::join_ticket::BrowserContentEdition::Demo,
            content_identity_sha256: "0123456789abcdef".repeat(4),
            mission_id: "Dem_Lei_MP".to_string(),
            mission_profile_id: None,
            expected_players: 2,
        },
        crate::multiplayer::join_ticket::InvitationLifetime::Timed,
    )
    .unwrap();
    let (client_in_tx, client_in_rx) = channel();
    let (_client_out_tx, client_out_rx) = channel();
    let mut client = connect_client_with_key_and_ticket(
        iroh::SecretKey::generate(),
        server.connect_string(),
        "ticketed".into(),
        client_in_tx,
        client_out_rx,
        &ticket.encode(),
    )
    .expect("connect ticketed native client");
    recv_matching(&client_in_rx, Duration::from_secs(10), |event| {
        matches!(event, NetEvent::AssignedLocalSeat(PlayerId(1)))
    });
    server.shutdown();
    client.shutdown();
}

#[test]
fn five_player_coop_routes_chat_and_peer_latency() {
    let (server_in_tx, server_in_rx) = channel();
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
            initial_snapshot_signal: Default::default(),
            assets_digest: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start five player host");
    let mut clients = Vec::new();
    for seat in 1..5 {
        let (incoming, rx) = channel();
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
    let (sender, _wire) = unbounded_channel();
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

#[test]
fn gameplay_input_requires_both_host_and_peer_snapshot_readiness() {
    for (host_frame, peer_frame) in [
        (None, None),
        (None, Some(0)),
        (Some(133), None),
        (Some(133), Some(133)),
    ] {
        let (context, events) = dispatch_test_context();
        let (sender, _wire) = unbounded_channel();
        let claim = {
            let mut peers = context.peers.lock();
            let claim = peers
                .sessions
                .claim_seat(PeerOwner::Native([7; 32]), "early", sender)
                .unwrap();
            peers.readiness.host_frame = host_frame;
            if let Some(frame) = peer_frame {
                peers
                    .sessions
                    .record_ready(claim.seat, claim.generation, frame)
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
fn story_modal_progress_recovers_authenticated_names_before_sim_seat_admission() {
    use robin_engine::multiplayer::{ModalInstanceId, ModalProgress, NetMsg};
    use robin_engine::player_command::ModalKind;
    let (context, events) = dispatch_test_context();
    let (sender, mut peer_wire) = unbounded_channel();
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
    let NetMsg::ModalProgress(remote) = peer_wire.try_recv().unwrap() else {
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
    let (sender, mut writer) = unbounded_channel();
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
        .record_ready(claim.seat, claim.generation, 0)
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
    let queued = std::iter::from_fn(|| writer.try_recv().ok()).collect::<Vec<_>>();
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
    let (sender, _writer) = unbounded_channel();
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
        .record_ready(claim.seat, claim.generation, 0)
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
    let (sender, _writer) = unbounded_channel();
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
        .record_ready(claim.seat, claim.generation, 0)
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

    let (first_in_tx, _first_in_rx) = channel();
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
            initial_snapshot_signal: Default::default(),
            assets_digest: Arc::new(StdMutex::new(None)),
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

    let (_second_in_tx, _second_in_rx) = channel();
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
            initial_snapshot_signal: Default::default(),
            assets_digest: Arc::new(StdMutex::new(None)),
            session_seats: Default::default(),
        },
        None,
    )
    .expect("start second campaign mission on the same endpoint");
    assert_eq!(second.endpoint_id(), endpoint_id);
    assert_eq!(second.connect_string(), frozen_addr);

    // The joiner dials the address it froze at mission 1 and is admitted to
    // mission 2's dispatch under its durable owner key.
    let (client_in_tx, client_in_rx) = channel();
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

    let error = super::prepare_peer_session(&context, PeerOwner::Native([3; 32]), "stale", false)
        .expect_err("a retired generation admits no new seats");
    assert!(error.to_string().contains("shutting down"));
}

// ─── Admission caps (pre-seat connection/admission bounds) ─────────

/// Hosted-content fixture mirroring `host_content_preflight_*` in
/// `multiplayer.rs`: a stalled joiner sits in content admission, before any
/// seat exists, which is exactly the state an admission cap must bound.
fn admission_test_hosted_content() -> super::super::HostedModContent {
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

    let cursor = Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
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
    let mission_archive = zip.finish().unwrap().into_inner();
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
        mission_archive,
        None,
    )
    .expect("build test full mod");
    let encoded = package.package.encode().expect("encode test full mod");
    super::super::HostedModContent::from_encoded(encoded).expect("hosted content")
}

fn admission_test_server(
    server_in_tx: std::sync::mpsc::Sender<NetEvent>,
    server_out_rx: Receiver<NetOutbound>,
) -> super::ServerHandle {
    start_server_with_key(
        iroh::SecretKey::generate(),
        ServerConfig {
            host_nickname: "host".into(),
            mission_id: "TestMission".into(),
            mission_seed: 42,
            sim_config: robin_engine::engine::SimConfig::default(),
            speech_timing_locale: None,
            expected_players: 2,
            browser_join_enabled: false,
        },
        ServerChannels {
            incoming_tx: server_in_tx,
            outgoing_rx: server_out_rx,
            frame_cursor: Arc::new(AtomicU32::new(0)),
            initial_snapshot: Arc::new(StdMutex::new(None)),
            initial_snapshot_signal: Default::default(),
            assets_digest: Default::default(),
            session_seats: Default::default(),
        },
        Some(admission_test_hosted_content()),
    )
    .expect("start admission-cap test host")
}

/// Dial the host from a raw endpoint, open the game stream and send `Hello`.
/// Returns the live connection halves; the caller decides whether to stall
/// (never send a content decision) or proceed.
async fn raw_hello(
    endpoint: &iroh::Endpoint,
    addr: &iroh::EndpointAddr,
    nickname: &str,
) -> (
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
) {
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        endpoint.connect(addr.clone(), crate::multiplayer::identity::GAME_ALPN),
    )
    .await
    .expect("raw connect bounded")
    .expect("raw connect");
    let (mut send, recv) = tokio::time::timeout(Duration::from_secs(10), conn.open_bi())
        .await
        .expect("open_bi bounded")
        .expect("open_bi");
    crate::multiplayer::framing::write_frame(
        &mut send,
        &NetMsg::Hello {
            protocol_version: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            nickname: nickname.to_owned(),
            browser_auth: None,
        },
    )
    .await
    .expect("write Hello");
    (conn, send, recv)
}

async fn read_first_frame(
    recv: &mut iroh::endpoint::RecvStream,
    budget: Duration,
) -> Result<Option<NetMsg>, String> {
    match tokio::time::timeout(
        budget,
        crate::multiplayer::framing::read_frame(
            recv,
            crate::multiplayer::InboundFramePolicy::ServerToClient,
        ),
    )
    .await
    {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("timed out waiting for a frame".into()),
    }
}

/// `expected_players = 2` caps concurrent pre-seat admissions at 4
/// (expected seats plus the preflight allowance, minimum 4). Four raw
/// joiners send `Hello`, receive the content offer and stall before any
/// content decision; a fifth must be refused promptly instead of joining
/// the stall, and once a staller disconnects a new joiner is admitted
/// again — with no seat consumed by any of it.
#[tokio::test]
async fn admission_cap_rejects_excess_pre_seat_hellos() {
    let (server_in_tx, server_in_rx) = channel();
    let (_server_out_tx, server_out_rx) = channel();
    let mut server = admission_test_server(server_in_tx, server_out_rx);
    let addr = crate::multiplayer::identity::parse_connect_addr(&server.connect_string())
        .expect("parse host connect string");

    let mut stallers = Vec::new();
    for index in 0..4 {
        let endpoint = crate::multiplayer::identity::bind_ephemeral_endpoint()
            .await
            .expect("bind staller endpoint");
        let (conn, send, mut recv) = raw_hello(&endpoint, &addr, &format!("stall{index}")).await;
        let frame = read_first_frame(&mut recv, Duration::from_secs(10))
            .await
            .expect("admitted staller receives a first frame");
        assert!(
            matches!(frame, Some(NetMsg::ContentOffer { .. })),
            "staller {index} is admitted into content admission: {frame:?}"
        );
        stallers.push((endpoint, conn, send, recv));
    }

    // The excess joiner: refused promptly (closed or typed Reject), never
    // admitted into the decision stall alongside the four holders.
    let excess_endpoint = crate::multiplayer::identity::bind_ephemeral_endpoint()
        .await
        .expect("bind excess endpoint");
    let excess = tokio::time::timeout(Duration::from_secs(10), async {
        let conn = match excess_endpoint
            .connect(addr.clone(), crate::multiplayer::identity::GAME_ALPN)
            .await
        {
            Ok(conn) => conn,
            Err(_) => return "closed",
        };
        let (mut send, mut recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => return "closed",
        };
        if crate::multiplayer::framing::write_frame(
            &mut send,
            &NetMsg::Hello {
                protocol_version: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
                nickname: "excess".into(),
                browser_auth: None,
            },
        )
        .await
        .is_err()
        {
            return "closed";
        }
        match read_first_frame(&mut recv, Duration::from_secs(10)).await {
            Ok(Some(NetMsg::ContentOffer { .. })) => "offer",
            Ok(Some(NetMsg::Reject { reason })) => {
                if reason.contains("admission") {
                    "reject"
                } else {
                    "other-reject"
                }
            }
            Ok(Some(other)) => {
                let _ = other;
                "other"
            }
            Ok(None) | Err(_) => "closed",
        }
    })
    .await
    .expect("excess admission attempt resolves promptly, not after a decision wait");
    assert!(
        excess == "closed" || excess == "reject",
        "excess pre-seat Hello is rejected promptly, got {excess}"
    );

    // Freeing one staller (disconnect) releases its admission slot: the
    // next joiner reaches content admission again.
    let (freed_endpoint, freed_conn, _freed_send, _freed_recv) = stallers.remove(0);
    drop(freed_conn);
    freed_endpoint.close().await;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut readmitted = false;
    while Instant::now() < deadline && !readmitted {
        let (conn, _send, mut recv) = raw_hello(&excess_endpoint, &addr, "readmitted").await;
        match read_first_frame(&mut recv, Duration::from_secs(2)).await {
            Ok(Some(NetMsg::ContentOffer { .. })) => readmitted = true,
            _ => {
                drop(conn);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    assert!(
        readmitted,
        "a freed admission slot admits the next pre-seat Hello"
    );

    // No rejected or stalled joiner consumed a seat.
    let _ = server_in_rx.recv_timeout(Duration::from_millis(200));
    let mut events = Vec::new();
    while let Ok(event) = server_in_rx.try_recv() {
        events.push(event);
    }
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, NetEvent::AssignedLocalSeat(_))),
        "stallers and the rejected excess joiner consumed no seat: {events:?}"
    );

    for (endpoint, conn, _send, _recv) in stallers {
        drop(conn);
        endpoint.close().await;
    }
    excess_endpoint.close().await;
    server.shutdown();
}

/// A second concurrent admission from the same remote endpoint id is
/// deduped with a typed `Reject` while the first is still pending; after
/// the first disconnects the same endpoint may admit again.
#[tokio::test]
async fn one_inflight_admission_per_endpoint() {
    let (server_in_tx, _server_in_rx) = channel();
    let (_server_out_tx, server_out_rx) = channel();
    let mut server = admission_test_server(server_in_tx, server_out_rx);
    let addr = crate::multiplayer::identity::parse_connect_addr(&server.connect_string())
        .expect("parse host connect string");
    let endpoint = crate::multiplayer::identity::bind_ephemeral_endpoint()
        .await
        .expect("bind shared endpoint");

    let (first_conn, _first_send, mut first_recv) = raw_hello(&endpoint, &addr, "first").await;
    let first = read_first_frame(&mut first_recv, Duration::from_secs(10))
        .await
        .expect("first admission receives a first frame");
    assert!(
        matches!(first, Some(NetMsg::ContentOffer { .. })),
        "first admission is admitted: {first:?}"
    );

    let (_second_conn, _second_send, mut second_recv) = raw_hello(&endpoint, &addr, "second").await;
    // Deduped promptly: either the typed Reject frame arrives, or the
    // connection closes under it (the queued Reject can lose the race
    // against the handler's connection drop, as on the pre-existing
    // `reject_opening` paths). What must not happen is a second
    // ContentOffer admitting it into the decision stall, or a timeout.
    match read_first_frame(&mut second_recv, Duration::from_secs(10)).await {
        Ok(Some(NetMsg::Reject { reason })) => assert!(
            reason.contains("another admission"),
            "typed dedup rejection names the duplicate admission: {reason}"
        ),
        Ok(Some(other)) => {
            panic!("second concurrent admission from the same endpoint is deduped, got {other:?}")
        }
        Ok(None) => {}
        Err(error) => assert!(
            !error.contains("timed out"),
            "second admission is refused promptly, not stalled: {error}"
        ),
    }

    // The shared endpoint stays bound, so dropping the handle alone does
    // not close the QUIC connection; close it explicitly to end admission 1.
    first_conn.close(0u32.into(), b"first admission ended");
    drop(first_conn);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut readmitted = false;
    while Instant::now() < deadline && !readmitted {
        let (conn, _send, mut recv) = raw_hello(&endpoint, &addr, "again").await;
        match read_first_frame(&mut recv, Duration::from_secs(2)).await {
            Ok(Some(NetMsg::ContentOffer { .. })) => readmitted = true,
            _ => {
                drop(conn);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    assert!(
        readmitted,
        "the endpoint may admit again once its first admission ended"
    );

    endpoint.close().await;
    server.shutdown();
}

#[test]
fn admission_permits_cover_expected_seats_plus_preflight_allowance() {
    // Floor of 4 for small hosts; expected + 2 above it (covers a preflight
    // alongside joiners and a retry overlapping its predecessor).
    assert_eq!(super::super::admission_permits_for(1), 4);
    assert_eq!(super::super::admission_permits_for(2), 4);
    assert_eq!(super::super::admission_permits_for(3), 5);
    assert_eq!(super::super::admission_permits_for(5), 7);
    assert_eq!(
        super::super::admission_permits_for(5),
        5 + 2,
        "the cap is expected seats plus the small preflight allowance"
    );
}

/// Guard semantics behind the wire tests: the semaphore bounds concurrent
/// slots, one endpoint registers once, and dropping a guard (the path every
/// reject/timeout/disconnect/panic exit takes) frees both its permit and
/// its endpoint registration.
#[test]
fn admission_guard_bounds_slots_and_releases_on_drop() {
    let (context, _events) = dispatch_test_context();
    assert_eq!(context.admission_semaphore.available_permits(), 4);

    let endpoint = PeerOwner::Native([7; 32]);
    let mut first = super::AdmissionGuard::new(&context).expect("first admission slot");
    first.register_endpoint(endpoint).unwrap();
    assert_eq!(context.admission_semaphore.available_permits(), 3);

    let mut duplicate = super::AdmissionGuard::new(&context).expect("second admission slot");
    let error = duplicate
        .register_endpoint(endpoint)
        .expect_err("one in-flight admission per endpoint");
    assert!(
        error.to_string().contains("another admission"),
        "duplicate registration is typed: {error}"
    );
    drop(duplicate);
    assert_eq!(
        context.admission_semaphore.available_permits(),
        3,
        "a failed registration frees its slot on drop, leaking no permit"
    );

    let mut rest = Vec::new();
    for byte in [8u8, 9, 10] {
        let mut guard = super::AdmissionGuard::new(&context).expect("remaining admission slot");
        guard
            .register_endpoint(PeerOwner::Native([byte; 32]))
            .unwrap();
        rest.push(guard);
    }
    assert_eq!(context.admission_semaphore.available_permits(), 0);
    assert!(
        super::AdmissionGuard::new(&context).is_none(),
        "excess admissions are refused, never queued"
    );

    drop(first);
    assert_eq!(context.admission_semaphore.available_permits(), 1);
    let mut recycled = super::AdmissionGuard::new(&context).expect("released slot is reusable");
    recycled
        .register_endpoint(endpoint)
        .expect("the endpoint registration was freed with the dropped guard");
    drop(recycled);
    drop(rest);
    assert_eq!(context.admission_semaphore.available_permits(), 4);
}

/// A peer that receives the content offer and never decides is cut off by
/// the (injected, short) decision timeout — the seam follows the existing
/// small-duration timeout tests rather than sleeping out the real bound.
/// The admission side runs on its own thread/runtime (the
/// `client/tests.rs` fake-host pattern): two raw iroh endpoints sharing one
/// current-thread test runtime starve each other's drivers.
#[tokio::test]
async fn decision_timeout_rejects_idle_admission() {
    let hosted = admission_test_hosted_content();
    let (addr_tx, addr_rx) = channel::<iroh::EndpointAddr>();
    let (result_tx, result_rx) = channel::<String>();
    let host = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("host runtime");
        runtime.block_on(async move {
            // The ephemeral binder sets no ALPN; the accepting side must
            // offer the game ALPN or TLS refuses the client's protocol.
            let host_endpoint = crate::multiplayer::identity::bind_endpoint(
                iroh::SecretKey::generate(),
                crate::multiplayer::identity::GAME_ALPN,
            )
            .await
            .expect("bind host endpoint");
            let _ = addr_tx.send(host_endpoint.addr());
            let incoming = host_endpoint.accept().await.expect("incoming connection");
            let conn = incoming.await.expect("peer handshake");
            let (mut send, mut recv) = conn.accept_bi().await.expect("peer stream");
            let result = super::admit_distributed_mod(
                &mut send,
                &mut recv,
                &hosted,
                host_endpoint.id().to_string(),
                // Short injected bound (production is 120 s); long enough
                // for the offer frame to reach the client before it fires.
                Duration::from_secs(2),
            )
            .await;
            let _ = result_tx.send(match result {
                Ok(_) => "admitted".into(),
                Err(error) => error.to_string(),
            });
            host_endpoint.close().await;
        });
    });
    let addr = addr_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("host address published");

    let client_endpoint = crate::multiplayer::identity::bind_ephemeral_endpoint()
        .await
        .expect("bind client endpoint");
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        client_endpoint.connect(addr, crate::multiplayer::identity::GAME_ALPN),
    )
    .await
    .expect("connect bounded")
    .expect("connect");
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.open_bi())
        .await
        .expect("open_bi bounded")
        .expect("open_bi");
    // Expose the stream to the server's accept_bi now (a bare open_bi sends
    // nothing on the wire). One stray byte leaves the server's decision
    // header incomplete, so its read stalls exactly like a client that
    // never decides; finishing the half would instead end that read at
    // once with a clean close. The send half stays open and idle.
    send.write_all(&[0])
        .await
        .expect("write stray decision byte");
    let offer = read_first_frame(&mut recv, Duration::from_secs(10))
        .await
        .expect("offer frame arrives");
    assert!(
        matches!(offer, Some(NetMsg::ContentOffer { .. })),
        "the idle peer received the offer it then stalls on: {offer:?}"
    );
    // Stall: send no ContentRequest/ContentReject.

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut outcome = None;
    while Instant::now() < deadline {
        match result_rx.try_recv() {
            Ok(result) => {
                outcome = Some(result);
                break;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        }
    }
    let outcome =
        outcome.expect("decision wait ends at the injected timeout, not the transfer budget");
    assert!(
        outcome.contains("content decision timed out"),
        "the rejection names the decision phase: {outcome}"
    );
    client_endpoint.close().await;
    let _ = host.join();
}
