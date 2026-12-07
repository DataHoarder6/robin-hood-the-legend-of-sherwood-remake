//! Authoritative host command dispatch. The parent owns socket lifetimes,
//! authenticated seats and admission; this module owns game-loop fan-out.
//!
//! Recoverable sends rely on the existing snapshot/reconnect protocol. Required
//! control sends cannot be dropped without splitting authoritative decisions.

use super::peer_limits::{PeerSendCause, PeerSendError, PeerWriter};
use super::*;

/// Delivery is a protocol decision, not a property of the socket API.
/// Recoverable state is replayed from the host cache on reconnect; required
/// controls cannot be reconstructed by that protocol. Diagnostics never gate
/// deterministic progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Delivery {
    Required,
    ReconnectRecoverable,
    Diagnostic,
}

impl Delivery {
    fn for_message(message: &NetMsg) -> Self {
        match message {
            NetMsg::StateHash { .. }
            | NetMsg::Note(_)
            | NetMsg::Chat { .. }
            | NetMsg::Cursor { .. } => Self::Diagnostic,
            NetMsg::InitialSnapshot { .. }
            | NetMsg::BeginSim { .. }
            | NetMsg::BroadcastInput { .. } => Self::ReconnectRecoverable,
            // New control messages default to required until their owner
            // explicitly establishes a recovery protocol.
            _ => Self::Required,
        }
    }
}

/// Queue one message for one peer and decide what its failure means.
///
/// `Some(error)` means that peer must be evicted: a full required or
/// reconnect-recoverable queue, or a closed required one. A closed
/// recoverable queue and every diagnostic failure return `None` (drop). The
/// host is never failed by one peer's queue.
fn queue_peer_message(
    writer: &PeerWriter,
    message: NetMsg,
    delivery: Delivery,
) -> Option<PeerSendError> {
    let Err(error) = writer.try_send(message) else {
        return None;
    };
    match (delivery, error.cause) {
        (Delivery::Diagnostic, _) => {
            tracing::debug!(
                seat = error.seat,
                cause = ?error.cause,
                "multiplayer diagnostic skipped for an unavailable peer writer"
            );
            None
        }
        (Delivery::ReconnectRecoverable, PeerSendCause::Closed) => {
            // The writer is owned by drive_server_peer_io, which races it
            // against the reader and releases this generation even if the
            // reader remains open. Recovery does not depend on reader EOF.
            tracing::warn!(
                seat = error.seat,
                "multiplayer writer closed; peer teardown will require snapshot recovery"
            );
            None
        }
        (Delivery::Required | Delivery::ReconnectRecoverable, _) => Some(error),
    }
}

/// [`queue_peer_message`] plus the eviction its policy names.
fn queue_peer_message_for(
    context: &ServerContext,
    writer: &PeerWriter,
    message: NetMsg,
    delivery: Delivery,
    reason: &'static str,
) {
    if let Some(error) = queue_peer_message(writer, message, delivery) {
        super::evict_peer(context, &error, reason);
    }
}

/// Re-send cached lifecycle state to a provisional/reconnected peer. Writer
/// closure is recoverable through generation-safe teardown and the next
/// handshake; unlike initial handshake queuing it must not fail the host.
pub(super) fn queue_cached_begin(
    context: &ServerContext,
    writer: &PeerWriter,
    frame: u32,
    start_epoch_ms: u64,
) {
    queue_peer_message_for(
        context,
        writer,
        NetMsg::BeginSim {
            frame,
            start_epoch_ms,
        },
        Delivery::ReconnectRecoverable,
        "cached BeginSim overflowed a peer queue",
    );
}

/// Take locally-produced messages from the game loop, stamp them with
/// seat 0 + a target frame, fan them out to every peer's writer
/// queue, AND echo them back into `incoming_tx` so the local game
/// loop applies them in the same input order every other machine
/// does.  Target frame = current sim frame + [`INPUT_DELAY_FRAMES`]
/// so peers (which receive the broadcast over the wire with some
/// latency) still have time to apply at the matching frame; if a peer
/// is already past the target, the rollback path picks up the slack.
pub(super) async fn run_server_outgoing_pump(
    context: Arc<ServerContext>,
    mut outgoing_async_rx: UnboundedReceiver<NetOutbound>,
) -> Result<(), MultiplayerError> {
    while let Some(msg) = outgoing_async_rx.recv().await {
        let _authority = context.session_dispatch.lock();
        validate_server_gameplay_outbound(&msg)?;
        match msg {
            NetOutbound::Latency { to, nonce, reply } => {
                route_latency(&context, PlayerId::HOST, to, nonce, reply)?
            }
            NetOutbound::Cursor { seat, state } => {
                broadcast_teammate_cursor(&context, seat, state)?
            }
            NetOutbound::Chat { text } => {
                if let Err(error) = robin_engine::multiplayer::validate_safe_display_text(
                    "chat message",
                    &text,
                    512,
                ) {
                    tracing::warn!(%error, "invalid local chat message rejected");
                    continue;
                }
                broadcast_chat(&context, context.host_nickname.clone(), text, "host")?
            }
            NetOutbound::Input {
                origin_frame,
                command,
            } => {
                let now = context.frame_cursor.load(Ordering::Relaxed);
                let (origin_frame, target) = schedule_input(now, origin_frame);
                let inp = PlayerInput::new(PlayerId::HOST, command);
                broadcast_input(&context, now, origin_frame, target, inp)?;
            }
            NetOutbound::StateHash(report) => {
                // Authoritative-host state hash: broadcast as a wire
                // `StateHash` to every peer.  No echo into our own
                // incoming channel — the local game loop already has
                // the value (it just computed the hash before pushing
                // here).
                broadcast_diagnostic(&context, NetMsg::StateHash(report));
            }
            NetOutbound::InitialSnapshot {
                frame,
                engine_bytes,
                state_hash,
            } => {
                // A peer can complete the handshake before mission
                // setup has produced the frame-0 snapshot.  Push the
                // snapshot to all currently-connected peers as soon
                // as it exists; later peers still receive it through
                // the handshake cache.  Record it under the same
                // dispatch gate that held the send, so a peer's ready
                // is validated against a snapshot it was really sent.
                context
                    .peers
                    .lock()
                    .sessions
                    .record_snapshot_broadcast(frame);
                broadcast_recoverable(
                    &context,
                    NetMsg::InitialSnapshot {
                        frame,
                        engine_bytes,
                        state_hash,
                    },
                );
            }
            NetOutbound::ReadyToSim { frame } => {
                let (begin, cached) = {
                    let mut p = context.peers.lock();
                    p.readiness.host_frame = Some(frame);
                    let begin = maybe_begin_sim_locked(&mut p, super::elapsed_ms(&context))?;
                    let cached = if begin.is_none() {
                        p.readiness.begun
                    } else {
                        None
                    };
                    (begin, cached)
                };
                super::connect_all_provisional_seats(&context);
                announce_begin_sim(&context, begin);
                if let Some((frame, start_epoch_ms)) = cached {
                    // Mirror cached BeginSim to host (barrier already begun).
                    let _ = context.incoming_tx.send(NetEvent::BeginSim {
                        frame,
                        start_epoch_ms,
                    });
                }
            }
            NetOutbound::ModalProposal { .. } => {
                tracing::error!("multiplayer host attempted to send a client-only modal proposal");
            }
            NetOutbound::ModalProgress(progress) => {
                broadcast_modal_progress(&context, progress)?;
            }
            NetOutbound::ModalDecision(decision) => {
                if decision.instance.session_id != context.session_id {
                    tracing::error!(
                        instance = ?decision.instance,
                        "multiplayer host rejected a modal decision for another session"
                    );
                    continue;
                }
                context
                    .peers
                    .lock()
                    .modals
                    .observe_decision(decision.clone());
                broadcast_msg_required(&context, NetMsg::ModalDecision(decision));
            }
            NetOutbound::CoopPauseDecision(decision) => {
                // Only the host drives this channel; clients are refused in
                // `client_outgoing::prepare`. Broadcast the exact decision so
                // every seat commits it at the same sim frame.
                broadcast_msg_required(&context, NetMsg::CoopPauseDecision(decision));
            }
            NetOutbound::CoopPauseAck(ack) => {
                // The host authors its own ack into this pump after adopting
                // the decision. Its barrier awaits seat 0 too, so echo the ack
                // into our own event loop as the host seat, exactly as a peer's
                // wire ack is routed in server.rs. Without it pause evicts peers.
                super::publish_host_event(
                    &context,
                    NetEvent::CoopPauseAck {
                        seat: PlayerId::HOST,
                        ack,
                    },
                );
            }
            NetOutbound::ReconnectForSnapshot { player_id, reason } => {
                drop_peer_for_snapshot(&context, player_id, reason);
            }
            NetOutbound::ReconnectAllForSnapshot { reason } => {
                drop_all_peers_for_snapshot(&context, reason);
            }
            NetOutbound::BeginSnapshotTransition { id, payload } => {
                begin_host_snapshot_transition(&context, id, payload)?;
            }
            NetOutbound::SnapshotTransitionReady { .. } => {
                tracing::error!(
                    "multiplayer host attempted to acknowledge its own snapshot transition"
                );
            }
            NetOutbound::ContentRequest { .. }
            | NetOutbound::ContentReject { .. }
            | NetOutbound::ContentReady { .. }
            | NetOutbound::ContentPrepared { .. } => {
                unreachable!("server gameplay outbound was validated before dispatch")
            }
        }
    }
    tracing::info!("server outgoing pump stopped");
    Ok(())
}

/// `NetOutbound::ReconnectForSnapshot`: drop one stale-input peer so it
/// reconnects for a full snapshot.
fn drop_peer_for_snapshot(context: &Arc<ServerContext>, player_id: PlayerId, reason: String) {
    assert_ne!(
        player_id,
        PlayerId::HOST,
        "authoritative host cannot reconnect itself for a stale input"
    );
    let writer = context.peers.lock().sessions.detach_writer(&player_id.0);
    if let Some(writer) = writer {
        tracing::warn!(
            ?player_id,
            %reason,
            "multiplayer: dropping peer for full-snapshot resynchronization"
        );
        // Tell the peer why this otherwise-graceful stream close
        // requires reconnecting. The queue drains this message
        // before observing that its last sender was dropped.
        if writer
            .try_send(NetMsg::ReconnectRequired {
                reason: reason.clone(),
            })
            .is_err()
        {
            tracing::warn!(
                ?player_id,
                "multiplayer: reconnect notice could not be queued to the detached writer"
            );
        }
        drop(writer);
        // The seat has no writer until it reconnects, so no shared page may
        // await it in the meantime.
        super::publish_session_seats(context);
    } else {
        tracing::warn!(
            ?player_id,
            %reason,
            "multiplayer: stale-input peer was already disconnected"
        );
    }
}

/// `NetOutbound::ReconnectAllForSnapshot`: reset readiness and drop every
/// peer for full-snapshot resynchronization.
pub(super) fn drop_all_peers_for_snapshot(context: &ServerContext, reason: String) {
    let senders = {
        let mut peers = context.peers.lock();
        peers.readiness.reset();
        peers.sessions.clear_ready();
        peers.sessions.detach_all_writers()
    };
    tracing::warn!(
        peers = senders.len(),
        %reason,
        "multiplayer: dropping every peer for full-snapshot resynchronization"
    );
    for writer in &senders {
        if writer
            .try_send(NetMsg::ReconnectRequired {
                reason: reason.clone(),
            })
            .is_err()
        {
            tracing::warn!(
                "multiplayer: reconnect notice could not be queued to a detached writer"
            );
        }
    }
    drop(senders);
    // Every seat left the simulation until the replacement mission releases
    // its own start barrier, so no shared page may await one in the meantime.
    super::publish_session_seats(context);
}

/// `NetOutbound::BeginSnapshotTransition`: queue Prepare to every current
/// writer under the peer-state lock, then commit if nobody is awaited.
fn begin_host_snapshot_transition(
    context: &Arc<ServerContext>,
    id: robin_engine::multiplayer::SnapshotTransitionId,
    payload: robin_engine::multiplayer::SnapshotTransitionPayload,
) -> Result<(), MultiplayerError> {
    assert_eq!(
        id.session_id, context.session_id,
        "host snapshot transition belongs to another multiplayer session"
    );
    let (committed, overflowed) = {
        let mut peers = context.peers.lock();
        assert!(
            peers.transitions.pending().is_none(),
            "another multiplayer snapshot transition is already pending"
        );
        let awaiting = peers
            .sessions
            .senders()
            .map(|(seat, _)| seat)
            .copied()
            .collect::<HashSet<_>>();
        let now_ms = super::elapsed_ms(context);
        let deadline_ms = now_ms.saturating_add(transition_budget_ms(&payload));
        tracing::info!(
            transition = ?id,
            payload_bytes = super::server_protocol::payload_bytes(&payload),
            budget_ms = transition_budget_ms(&payload),
            awaiting = ?awaiting,
            "multiplayer: snapshot transition prepared"
        );
        peers.transitions.begin(PendingSnapshotTransition {
            id,
            payload: payload.clone(),
            awaiting,
            answered: HashSet::new(),
            started_ms: now_ms,
            deadline_ms,
        });
        let prepare = NetMsg::PrepareSnapshotTransition { id, payload };
        // Keep the peer-state lock until every current writer has had its
        // Prepare queued. Otherwise its reader could disconnect, empty the
        // readiness set, and queue Commit first. Overflow is only collected
        // here: eviction takes this same lock, so it runs after the release.
        let overflowed = peers
            .sessions
            .senders()
            .filter_map(|(_, writer)| writer.try_send(prepare.clone()).err())
            .collect::<Vec<_>>();
        (take_committed_snapshot_transition(&mut peers), overflowed)
    };
    for error in overflowed {
        super::evict_peer(
            context,
            &error,
            "snapshot transition Prepare overflowed a peer queue",
        );
    }
    commit_snapshot_transition(context, committed);
    Ok(())
}

/// Names come from authenticated connections even before their ConnectSeat
/// commands execute, so an opening briefing can identify slow-loading peers.
pub(super) fn broadcast_modal_progress(
    context: &ServerContext,
    mut progress: robin_engine::multiplayer::ModalProgress,
) -> Result<(), MultiplayerError> {
    if progress.instance.session_id != context.session_id {
        return Err(MultiplayerError::LocalState(
            "modal progress belongs to another session".into(),
        ));
    }
    {
        let mut peers = context.peers.lock();
        progress.player_names = (0..peers.sessions.expected_players())
            .map(|seat| format!("Player {}", seat + 1))
            .collect();
        progress.player_names[0] = context.host_nickname.clone();
        for (seat, _) in peers.sessions.senders() {
            progress.player_names[*seat as usize] =
                peers.sessions.nickname(PlayerId(*seat)).to_owned();
        }
        peers.modals.observe_progress(progress.clone());
    }
    super::publish_host_event(context, NetEvent::ModalProgress(progress.clone()));
    broadcast_msg_required(context, NetMsg::ModalProgress(progress));
    Ok(())
}

pub(super) fn validate_server_gameplay_outbound(
    outgoing: &NetOutbound,
) -> Result<(), MultiplayerError> {
    match outgoing {
        NetOutbound::Latency { .. }
        | NetOutbound::Chat { .. }
        | NetOutbound::Cursor { .. }
        | NetOutbound::Input { .. }
        | NetOutbound::StateHash { .. }
        | NetOutbound::InitialSnapshot { .. }
        | NetOutbound::ReadyToSim { .. }
        | NetOutbound::ModalDecision { .. }
        | NetOutbound::CoopPauseDecision { .. }
        | NetOutbound::CoopPauseAck(_)
        | NetOutbound::ModalProgress(_)
        | NetOutbound::ReconnectForSnapshot { .. }
        | NetOutbound::ReconnectAllForSnapshot { .. }
        | NetOutbound::BeginSnapshotTransition { .. } => Ok(()),
        NetOutbound::ModalProposal { .. }
        | NetOutbound::SnapshotTransitionReady { .. }
        | NetOutbound::ContentRequest { .. }
        | NetOutbound::ContentReject { .. }
        | NetOutbound::ContentReady { .. }
        | NetOutbound::ContentPrepared { .. } => Err(MultiplayerError::LocalState(
            "multiplayer host queued a client-only output".into(),
        )),
    }
}

pub(super) fn announce_begin_sim(
    context: &ServerContext,
    begin: Option<(u32, u64, Vec<PeerWriter>)>,
) {
    if let Some((begin_frame, start_epoch_ms, writers)) = begin {
        tracing::info!(
            frame = begin_frame,
            start_epoch_ms,
            "multiplayer: ready barrier complete"
        );
        super::publish_host_event(
            context,
            NetEvent::BeginSim {
                frame: begin_frame,
                start_epoch_ms,
            },
        );
        for writer in writers {
            queue_peer_message_for(
                context,
                &writer,
                NetMsg::BeginSim {
                    frame: begin_frame,
                    start_epoch_ms,
                },
                Delivery::ReconnectRecoverable,
                "begin-sim broadcast overflowed a peer queue",
            );
        }
    }
}

/// Send one message to every connected peer's writer queue.
pub(super) fn broadcast_recoverable(context: &ServerContext, msg: NetMsg) {
    broadcast_with_delivery(context, msg, Delivery::ReconnectRecoverable);
}

fn broadcast_diagnostic(context: &ServerContext, msg: NetMsg) {
    broadcast_with_delivery(context, msg, Delivery::Diagnostic);
}

fn broadcast_with_delivery(context: &ServerContext, msg: NetMsg, delivery: Delivery) {
    assert_eq!(
        Delivery::for_message(&msg),
        delivery,
        "incorrect multiplayer delivery policy"
    );
    let to_send: Vec<PeerWriter> = {
        let p = context.peers.lock();
        p.sessions
            .senders()
            .map(|(_, writer)| writer.clone())
            .collect()
    };
    for writer in to_send {
        queue_peer_message_for(
            context,
            &writer,
            msg.clone(),
            delivery,
            "broadcast overflowed a peer queue",
        );
    }
}

/// Queue an authoritative message for every currently connected peer. A peer
/// whose queue overflows is evicted and recovers through the snapshot
/// reconnect; the host is never failed by one peer's queue.
pub(super) fn broadcast_msg_required(context: &ServerContext, msg: NetMsg) {
    assert_eq!(
        Delivery::for_message(&msg),
        Delivery::Required,
        "required broadcast must contain an authoritative control"
    );
    let to_send: Vec<PeerWriter> = {
        let peers = context.peers.lock();
        peers
            .sessions
            .senders()
            .map(|(_, writer)| writer.clone())
            .collect()
    };
    for writer in to_send {
        queue_peer_message_for(
            context,
            &writer,
            msg.clone(),
            Delivery::Required,
            "authoritative broadcast overflowed a peer queue",
        );
    }
}

/// How far ahead of the host cursor a peer's `origin_frame` may claim to be.
///
/// A paced client predicts at most one state-hash publication interval past
/// the newest host clock sample (`MultiplayerTiming::prediction_limit_reached`),
/// so a larger origin cannot describe a frame the host ever scheduled.
pub(super) const PEER_INPUT_ORIGIN_LEAD_LIMIT_FRAMES: u32 = crate::multiplayer::STATE_HASH_INTERVAL;

/// The `(accepted origin, target frame)` pair for one input stamped against
/// the host cursor `now`.
///
/// `origin_frame` is the sender's own frame, so it may lower-bound the target
/// (a slightly-ahead sender must not receive its own input in the past), but
/// it may not schedule the host's future without limit. A sender behind the
/// host keeps its own origin: `now.max(origin)` already schedules it at `now`.
pub(super) fn schedule_input(now: u32, origin_frame: u32) -> (u32, u32) {
    let origin_frame = origin_frame.min(now.saturating_add(PEER_INPUT_ORIGIN_LEAD_LIMIT_FRAMES));
    (
        origin_frame,
        now.max(origin_frame).saturating_add(INPUT_DELAY_FRAMES),
    )
}

/// Send a [`NetMsg::BroadcastInput`] to every peer plus echo it into
/// the local game-loop event stream.  A send failure just means that
/// peer's writer task ended; the peer I/O driver releases its generation
/// without waiting for the reader and emits `DisconnectSeat` on the way out.
/// The echo is the one queue a peer shares with the host, so its overflow is
/// returned: the caller ends the peer that caused it or fails the host for its
/// own input.
pub(super) fn broadcast_input(
    context: &ServerContext,
    server_frame: u32,
    origin_frame: u32,
    target_frame: u32,
    mut inp: PlayerInput,
) -> Result<(), MultiplayerError> {
    // Anchor frame-derived command consequences (currently the cheat
    // teleport's fade and star titbits) to the authoritative target frame.
    // Every seat applies this same stamped command at that frame, whether it
    // arrives in time or through rollback, so their derived state agrees.
    if let robin_engine::player_command::PlayerCommand::TeleportSelectedToPoint {
        target_frame: anchor,
        ..
    } = &mut inp.command
    {
        *anchor = Some(target_frame);
    }
    // Local fan-in: feed the input back into our own game loop.
    let producer = if inp.player_id == PlayerId::HOST {
        "host"
    } else {
        "peer"
    };
    super::try_publish_event(
        context,
        NetEvent::Input {
            server_frame,
            origin_frame,
            target_frame,
            input: inp.clone(),
        },
        producer,
    )?;

    broadcast_recoverable(
        context,
        NetMsg::BroadcastInput {
            server_frame,
            origin_frame,
            target_frame,
            input: inp,
        },
    );
    Ok(())
}

/// Publish text using only the authenticated connection's display name.
pub(super) fn broadcast_chat(
    context: &ServerContext,
    nickname: String,
    text: String,
    producer: &'static str,
) -> Result<(), MultiplayerError> {
    let message = NetMsg::Chat {
        nickname: nickname.clone(),
        text: text.clone(),
    };
    // Local host publications need the same bounds as decoded remote frames.
    robin_engine::multiplayer::decode_msg(&robin_engine::multiplayer::encode_msg(&message))
        .map_err(|error| MultiplayerError::RemoteProtocol(error.into()))?;
    super::try_publish_event(
        context,
        NetEvent::Note(format!("{nickname}: {text}")),
        producer,
    )?;
    broadcast_diagnostic(context, message);
    Ok(())
}

/// Relay a cursor under the seat the host authenticated for this connection.
fn teammate_cursor_msg(
    seat: PlayerId,
    state: robin_engine::multiplayer::CursorWireState,
) -> NetMsg {
    NetMsg::Cursor { seat, state }
}

pub(super) fn broadcast_teammate_cursor(
    context: &ServerContext,
    seat: PlayerId,
    state: robin_engine::multiplayer::CursorWireState,
) -> Result<(), MultiplayerError> {
    broadcast_with_delivery(
        context,
        teammate_cursor_msg(seat, state),
        Delivery::Diagnostic,
    );
    Ok(())
}

pub(super) fn route_latency(
    context: &ServerContext,
    from: PlayerId,
    to: PlayerId,
    nonce: u32,
    reply: bool,
) -> Result<(), MultiplayerError> {
    if to == PlayerId::HOST {
        let producer = if from == PlayerId::HOST {
            "host"
        } else {
            "peer"
        };
        super::try_publish_event(context, NetEvent::Latency { from, nonce, reply }, producer)?;
    } else {
        let writer = context
            .peers
            .lock()
            .sessions
            .senders()
            .find(|(seat, _)| **seat == to.0)
            .map(|(_, writer)| writer.clone());
        if let Some(writer) = writer
            && let Err(error) = writer.try_send(NetMsg::Latency {
                from,
                to,
                nonce,
                reply,
            })
        {
            super::evict_peer(context, &error, "latency relay overflowed a peer queue");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_input_clamps_to_the_prediction_lead() {
        let now = 100;
        let limit = PEER_INPUT_ORIGIN_LEAD_LIMIT_FRAMES;
        let clamped = (now + limit, now + limit + INPUT_DELAY_FRAMES);
        assert_eq!(schedule_input(now, u32::MAX), clamped);
        assert_eq!(schedule_input(now, now + limit), clamped);
        assert_eq!(schedule_input(now, now + limit + 1), clamped);
        assert_eq!(
            schedule_input(now, now + 1),
            (now + 1, now + 1 + INPUT_DELAY_FRAMES)
        );
        assert_eq!(schedule_input(now, 0), (0, now + INPUT_DELAY_FRAMES));
        assert_eq!(schedule_input(u32::MAX - 4, u32::MAX), (u32::MAX, u32::MAX));
    }

    #[test]
    fn host_coop_pause_ack_is_accepted_as_local_outbound() {
        // Host-authored ack must pass validation or the pause barrier never
        // sees seat 0 and every pause evicts all peers at the deadline.
        let ack = robin_engine::multiplayer::CoopPauseAck {
            decision_id: 7,
            frame: 512,
        };
        let outbound = NetOutbound::CoopPauseAck(ack);
        assert!(validate_server_gameplay_outbound(&outbound).is_ok());
    }

    #[test]
    fn only_snapshot_reconstructible_messages_are_reconnect_recoverable() {
        assert_eq!(
            Delivery::for_message(&NetMsg::BeginSim {
                frame: 2,
                start_epoch_ms: 3
            }),
            Delivery::ReconnectRecoverable
        );
        assert_eq!(
            Delivery::for_message(&NetMsg::InitialSnapshot {
                frame: 2,
                engine_bytes: vec![1],
                state_hash: 0,
            }),
            Delivery::ReconnectRecoverable
        );
        assert_eq!(
            Delivery::for_message(&NetMsg::Note("diagnostic".into())),
            Delivery::Diagnostic
        );
        assert_eq!(
            Delivery::for_message(&NetMsg::CommitSnapshotTransition {
                id: robin_engine::multiplayer::SnapshotTransitionId {
                    session_id: MultiplayerSessionId([4; 32]),
                    sequence: 1
                }
            }),
            Delivery::Required
        );
    }

    #[test]
    fn client_cursor_relay_stamps_authenticated_seat() {
        let seat = PlayerId(4);
        let state = robin_engine::multiplayer::CursorWireState {
            map_x: 3.0,
            map_y: 5.0,
            sprite_id: 7,
        };
        let message = teammate_cursor_msg(seat, state);
        assert!(
            matches!(message, NetMsg::Cursor { seat: stamped, state: relayed }
                if stamped == seat && relayed.map_x == 3.0 && relayed.sprite_id == 7)
        );
    }

    #[test]
    fn cursor_is_diagnostic_delivery() {
        let message = NetMsg::Cursor {
            seat: PlayerId(3),
            state: robin_engine::multiplayer::CursorWireState {
                map_x: 1.0,
                map_y: 2.0,
                sprite_id: 4,
            },
        };
        assert_eq!(Delivery::for_message(&message), Delivery::Diagnostic);
    }

    #[test]
    fn closed_writer_delivery_distinguishes_controls_from_recovery_and_diagnostics() {
        let (sender, receiver) = super::super::peer_limits::test_writer(1, 1, 8, 1024 * 1024);
        drop(receiver);
        let message = || NetMsg::Note("test".into());
        assert!(queue_peer_message(&sender, message(), Delivery::Required).is_some());
        assert!(queue_peer_message(&sender, message(), Delivery::ReconnectRecoverable).is_none());
        assert!(queue_peer_message(&sender, message(), Delivery::Diagnostic).is_none());
    }

    #[test]
    fn cached_begin_preserves_payload_and_allows_disconnected_peer_recovery() {
        let (sender, mut receiver) = super::super::peer_limits::test_writer(1, 1, 8, 1024 * 1024);
        queue_peer_message(
            &sender,
            NetMsg::BeginSim {
                frame: 41,
                start_epoch_ms: 73,
            },
            Delivery::ReconnectRecoverable,
        );
        assert!(matches!(
            receiver.try_recv().unwrap().msg,
            NetMsg::BeginSim {
                frame: 41,
                start_epoch_ms: 73
            }
        ));
        drop(receiver);
        // Cached BeginSim is reconstructible at the next admission, unlike
        // a live-session irreversible control. It must not stop the host.
        assert!(
            queue_peer_message(
                &sender,
                NetMsg::BeginSim {
                    frame: 42,
                    start_epoch_ms: 74,
                },
                Delivery::ReconnectRecoverable,
            )
            .is_none()
        );
    }
}
