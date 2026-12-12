//! Native server transport lifecycle; shared framing stays in the parent.
use super::*;

/// The campaign-scoped iroh endpoint and its long-lived accept runtime. Bound
/// once for the whole host-owned campaign; each mission only rotates the
/// dispatch slot, so the direct address a joiner dials never changes (D07/H36).
pub(super) struct CampaignEndpoint {
    pub(super) endpoint_id: EndpointId,
    pub(super) endpoint_addr: EndpointAddr,
    /// Shared with the long-lived accept loop: every mission installs its
    /// context here, so openings reach the currently active generation.
    pub(super) dispatch: Arc<Mutex<Option<Arc<ServerContext>>>>,
    pub(super) shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub(super) runtime_thread: Option<JoinHandle<()>>,
}

/// Bind the one endpoint a campaign owns and run its accept loop for the whole
/// campaign. The runtime thread outlives every per-mission runtime; only
/// campaign teardown signals `shutdown_tx` and closes the endpoint.
pub(super) fn bind_campaign_endpoint(
    key: SecretKey,
    retained_relay: Option<iroh::RelayUrl>,
    browser_join_enabled: bool,
    dispatch: Arc<Mutex<Option<Arc<ServerContext>>>>,
) -> std::io::Result<(
    EndpointId,
    EndpointAddr,
    JoinHandle<()>,
    tokio::sync::watch::Sender<bool>,
)> {
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let (startup_tx, startup_rx) =
        std::sync::mpsc::sync_channel::<Result<(EndpointId, EndpointAddr), MultiplayerError>>(1);
    let runtime_thread = thread::Builder::new()
        .name("mp-campaign-endpoint".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = startup_tx
                        .send(Err(MultiplayerError::transport("build tokio runtime", e)));
                    return;
                }
            };
            rt.block_on(async move {
                let endpoint = match bind_endpoint_with_relay(key, GAME_ALPN, retained_relay).await {
                    Ok(endpoint) => endpoint,
                    Err(e) => {
                        let _ = startup_tx.send(Err(e));
                        return;
                    }
                };
                if browser_join_enabled {
                    if tokio::time::timeout(Duration::from_secs(15), endpoint.online())
                        .await
                        .is_err()
                    {
                        endpoint.close().await;
                        let _ = startup_tx.send(Err(MultiplayerError::Unavailable(
                            "iroh relay did not become reachable within 15 seconds; disable browser join-link publication for a native-only game"
                                .into(),
                        )));
                        return;
                    }
                    if endpoint.addr().relay_urls().next().is_none() {
                        endpoint.close().await;
                        let _ = startup_tx.send(Err(MultiplayerError::Unavailable(
                            "iroh reported online without a relay URL; a browser invitation cannot be published"
                                .into(),
                        )));
                        return;
                    }
                }
                let id = endpoint.id();
                let addr = endpoint.addr();
                if startup_tx.send(Ok((id, addr.clone()))).is_err() {
                    endpoint.close().await;
                    return;
                }
                let accept = tokio::spawn(run_campaign_accept_loop(
                    Arc::clone(&dispatch),
                    endpoint.clone(),
                ));
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
                accept.abort();
                let _ = accept.await;
                endpoint.close().await;
                tracing::info!("campaign multiplayer endpoint stopped");
            });
        })?;

    let (id, addr) = match startup_rx.recv() {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            let _ = shutdown_tx.send(true);
            let _ = runtime_thread.join();
            return Err(std::io::Error::other(err));
        }
        Err(e) => {
            let _ = shutdown_tx.send(true);
            let _ = runtime_thread.join();
            return Err(std::io::Error::other(MultiplayerError::transport(
                "campaign endpoint startup channel closed",
                e,
            )));
        }
    };
    Ok((id, addr, runtime_thread, shutdown_tx))
}

/// Install this mission as the campaign accept loop's dispatch only once its
/// runtime thread exists. A failed spawn must leave no dead context installed
/// and must not retain the campaign lease through a stale dispatch.
pub(super) fn install_mission_dispatch(
    dispatch: &Mutex<Option<Arc<ServerContext>>>,
    context: Arc<ServerContext>,
    spawned: std::io::Result<JoinHandle<()>>,
) -> std::io::Result<JoinHandle<()>> {
    let handle = spawned?;
    *dispatch.lock() = Some(context);
    Ok(handle)
}

/// Retire this mission's admission authority. Called at the very start of
/// `shutdown`, before the commit drain or thread joins, so an in-flight
/// `handle_incoming_peer` cannot admit a frozen-address reconnect into a
/// generation that is already ending. Live generations keep H17 reconnect.
pub(super) fn retire_dispatch(
    dispatch: &Mutex<Option<Arc<ServerContext>>>,
    cancellation: &AtomicBool,
) {
    cancellation.store(true, Ordering::Release);
    *dispatch.lock() = None;
}

/// RAII admission slot for one pre-seat connection. Acquired in the accept
/// loop before a task is spawned (so pre-`Hello` floods are bounded by the
/// same semaphore family as admission; every pre-`Hello` phase that follows
/// is already bounded by `HANDSHAKE_FRAME_TIMEOUT`), held through `Hello`
/// authentication and content admission, and released either at the seat
/// claim handoff (success) or when the guard drops on any other exit —
/// reject, timeout, disconnect, panic or task abort all drop the future
/// that owns it. `register_endpoint` additionally enforces one in-flight
/// admission per remote endpoint id.
pub(super) struct AdmissionGuard {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    in_flight: Arc<Mutex<HashSet<PeerOwner>>>,
    endpoint: Option<PeerOwner>,
}

impl AdmissionGuard {
    pub(super) fn new(context: &ServerContext) -> Option<Self> {
        Arc::clone(&context.admission_semaphore)
            .try_acquire_owned()
            .ok()
            .map(|permit| Self {
                permit: Some(permit),
                in_flight: Arc::clone(&context.admissions_in_flight),
                endpoint: None,
            })
    }

    pub(super) fn register_endpoint(
        &mut self,
        endpoint: PeerOwner,
    ) -> Result<(), MultiplayerError> {
        if !self.in_flight.lock().insert(endpoint) {
            return Err(MultiplayerError::Handshake(
                "another admission from this endpoint is already in progress".into(),
            ));
        }
        self.endpoint = Some(endpoint);
        Ok(())
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if let Some(endpoint) = self.endpoint.take() {
            self.in_flight.lock().remove(&endpoint);
        }
        drop(self.permit.take());
    }
}

/// Accept loop for the campaign's one endpoint. Each opening is handed to the
/// mission whose dispatch is currently installed; with no active mission the
/// connection is dropped rather than admitted into a stale generation.
async fn run_campaign_accept_loop(
    dispatch: Arc<Mutex<Option<Arc<ServerContext>>>>,
    endpoint: Endpoint,
) {
    while let Some(incoming) = endpoint.accept().await {
        let Some(context) = dispatch.lock().clone() else {
            tracing::warn!("multiplayer: incoming connection with no active mission dispatch");
            continue;
        };
        // Bound simultaneous pre-seat connection tasks before spawning any:
        // past the cap the opening is dropped promptly, never queued into a
        // decision wait.
        let Some(admission) = AdmissionGuard::new(&context) else {
            tracing::warn!(
                "multiplayer: rejecting incoming connection; pre-seat admission capacity reached"
            );
            continue;
        };
        tokio::spawn(async move {
            let cancelled = context.cancellation.load(Ordering::Acquire);
            if let Err(e) = handle_incoming_peer(Arc::clone(&context), incoming, admission).await
                && !cancelled
                && !context.cancellation.load(Ordering::Acquire)
            {
                tracing::warn!("incoming peer handler ended: {e}");
            }
        });
    }
    tracing::info!("multiplayer accept loop stopped");
}

// ─── Server ──────────────────────────────────────────────────────

/// Handle to one mission's dispatch on a campaign-owned iroh endpoint.
///
/// Shutdown is deterministic: the shutdown signal ends the mission's outgoing
/// pump and watchdog, the commit drain finishes, and the mission runtime plus
/// its bridge thread are joined before `shutdown` returns. The endpoint stays
/// bound — it belongs to the campaign and is closed only at teardown, so a
/// joiner's frozen connect string survives mission rotation (D07 / H36).
/// Drop the handle before creating the next mission transport: retained
/// handles keep the campaign lease so they cannot publish stale handoffs.
pub struct ServerHandle {
    /// `(local_seat, mission_seed)` the server is operating with.
    pub local_seat: PlayerId,
    pub mission_seed: u64,
    pub(super) session_id: MultiplayerSessionId,
    pub(super) endpoint_id: EndpointId,
    pub(super) endpoint_addr: EndpointAddr,
    pub(super) host_key: SecretKey,
    pub(super) mission_id: String,
    pub(super) context: Arc<ServerContext>,
    pub(super) preserve_on_shutdown: bool,
    pub(super) cancellation: Arc<AtomicBool>,
    pub(super) shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub(super) runtime_thread: Option<JoinHandle<()>>,
    pub(super) bridge_thread: Option<JoinHandle<()>>,
    /// The campaign accept loop reads this to route openings to the active
    /// mission. A shutdown clears it; the next mission installs its own.
    pub(super) dispatch: Arc<Mutex<Option<Arc<ServerContext>>>>,
}

impl ServerHandle {
    pub fn session_id(&self) -> MultiplayerSessionId {
        self.session_id
    }

    /// The stable public id peers dial to reach this server.
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint_id
    }

    /// Full endpoint address (id + transport addresses) as a connect
    /// string for [`connect_client`].  Lets peers dial explicit direct
    /// addresses without relay/DNS lookup (tests, LAN-only setups).
    pub fn connect_string(&self) -> String {
        serde_json::to_string(&self.endpoint_addr).expect("EndpointAddr serialization cannot fail")
    }

    pub fn browser_join_ticket(
        &self,
        content_edition: crate::multiplayer::join_ticket::BrowserContentEdition,
        content_identity_sha256: String,
        mission_profile_id: Option<u32>,
        expected_players: u32,
        lifetime: crate::multiplayer::join_ticket::InvitationLifetime,
    ) -> Result<crate::multiplayer::join_ticket::BrowserJoinTicket, MultiplayerError> {
        crate::multiplayer::join_ticket::BrowserJoinTicket::issue(
            &self.host_key,
            &self.endpoint_addr,
            self.session_id.0,
            try_current_epoch_ms()? / 1000,
            crate::multiplayer::join_ticket::BrowserJoinTicketContent {
                content_edition,
                content_identity_sha256,
                mission_id: self.mission_id.clone(),
                mission_profile_id,
                expected_players,
            },
            lifetime,
        )
    }

    pub fn shutdown(&mut self) {
        // Retire admission before the commit drain or any join: a connection
        // already in flight must not claim a seat on this dying mission.
        retire_dispatch(&self.dispatch, &self.cancellation);
        if self.preserve_on_shutdown {
            publish_context_continuation(&self.context);
            self.preserve_on_shutdown = false;
        } else {
            self.context.host_left.store(true, Ordering::Release);
        }
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.runtime_thread.take()
            && handle.join().is_err()
        {
            tracing::error!("multiplayer mission runtime panicked during shutdown");
        }
        if let Some(handle) = self.bridge_thread.take()
            && handle.join().is_err()
        {
            tracing::error!("multiplayer server outgoing bridge panicked during shutdown");
        }
        // The socket stays bound until campaign teardown so the joiner's frozen
        // connect string remains valid across the handoff (D07 / H36). Admission
        // was already retired at the top of this method.
    }

    pub(in crate::multiplayer) fn preserve_session_for_next_mission(&mut self) {
        self.preserve_on_shutdown = true;
    }

    /// Seats whose acknowledgement the pending snapshot-transition commit
    /// still waits for, or `None` when no transition is pending.
    pub(crate) fn transition_awaiting_seats(&self) -> Option<Vec<u8>> {
        let peers = self.context.peers.lock();
        let mut awaiting = peers
            .transitions
            .pending()?
            .awaiting
            .iter()
            .copied()
            .collect::<Vec<_>>();
        awaiting.sort_unstable();
        Some(awaiting)
    }
}

pub(super) fn publish_context_continuation(context: &ServerContext) {
    let peers = context.peers.lock();
    let (owner_seats, parked_age_ms) = peers
        .sessions
        .continuation_reservations_at(i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX));
    publish_host_session_continuation(
        &context.campaign,
        HostSessionContinuation {
            host_endpoint_id: context.host_endpoint_id,
            session_id: context.session_id,
            expected_players: peers.sessions.expected_players(),
            owner_seats,
            parked_age_ms,
            invite_required: context.invite_required,
            relay_url: context.relay_url.lock().clone(),
        },
    );
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Per-peer state tracked by the server.  Wrapped in an `Arc<Mutex<>>`
/// so the accept task, the outgoing pump, and each per-peer task can
/// share access.
pub(super) struct ServerPeers {
    pub(super) sessions: PeerSessions,
    pub(super) readiness: ReadyBarrier,
    pub(super) transitions: SnapshotTransitions,
    pub(super) modals: robin_engine::multiplayer::ModalRecoveryState,
    /// Every host-authoritative `ConnectSeat` this mission transport has
    /// published, in publication order. A broadcast reaches only the
    /// writers connected at publication time, so a peer admitted later
    /// would otherwise never learn that an earlier seat connected into
    /// the same journal (the Tier-2 late-joiner desync). The opening
    /// queue replays the relevant slice to the joiner alone; see
    /// [`ServerPeers::connect_seat_replay`].
    pub(super) connect_seat_history: Vec<PublishedConnectSeat>,
}

/// One published seat-connect input with the exact stamps it was
/// broadcast at, retained for directed replay to later joiners.
#[derive(Clone, Debug)]
pub(super) struct PublishedConnectSeat {
    /// The seat the connect materialises (`ConnectSeat.player_id`).
    pub(super) seat: u8,
    pub(super) server_frame: u32,
    pub(super) origin_frame: u32,
    pub(super) target_frame: u32,
    pub(super) input: PlayerInput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum SeatClaimKind {
    Fresh,
    Reconnect,
    ActiveReplacement,
}

#[derive(Debug)]
pub(super) struct SeatClaim {
    pub(super) seat: u8,
    pub(super) generation: u64,
    pub(super) kind: SeatClaimKind,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum InactivePeerSession {
    Released,
    Superseded { current_generation: u64 },
    Detached,
}

/// Not serde: `Protocol` carries the typed transport error.
#[derive(Clone, Debug)]
pub(super) enum PeerDispatchFailure {
    Inactive {
        seat: PlayerId,
        generation: u64,
        kind: InactivePeerSession,
    },
    Protocol(MultiplayerError),
}

impl std::error::Error for PeerDispatchFailure {}

impl std::fmt::Display for PeerDispatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inactive {
                seat,
                generation,
                kind,
            } => {
                write!(f, "peer {seat:?} generation {generation} ")?;
                match kind {
                    InactivePeerSession::Released => {
                        f.write_str("has no active authenticated session")
                    }
                    InactivePeerSession::Superseded { current_generation } => {
                        write!(f, "was superseded by generation {current_generation}")
                    }
                    InactivePeerSession::Detached => f.write_str("has a detached writer"),
                }
            }
            Self::Protocol(error) => error.fmt(f),
        }
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum PeerReaderExit {
    Closed,
    /// No new reader effects are authorized, but the old writer may own
    /// terminal frames queued before detachment, replacement, or release.
    Inactive,
}

pub(super) fn peer_reader_dispatch_result(
    result: Result<(), PeerDispatchFailure>,
) -> Result<Option<PeerReaderExit>, MultiplayerError> {
    match result {
        Ok(()) => Ok(None),
        Err(error @ PeerDispatchFailure::Inactive { .. }) => {
            tracing::debug!(%error, "peer reader lost authority; draining its existing writer");
            Ok(Some(PeerReaderExit::Inactive))
        }
        Err(PeerDispatchFailure::Protocol(error)) => Err(error),
    }
}

impl ServerPeers {
    pub(super) fn new(expected_players: u32) -> Self {
        Self {
            sessions: PeerSessions::new(expected_players),
            readiness: ReadyBarrier::default(),
            transitions: SnapshotTransitions::default(),
            modals: Default::default(),
            connect_seat_history: Vec::new(),
        }
    }

    pub(super) fn from_continuation(continuation: &HostSessionContinuation) -> Self {
        Self {
            sessions: PeerSessions::from_continuation(continuation),
            readiness: ReadyBarrier::default(),
            transitions: SnapshotTransitions::default(),
            modals: Default::default(),
            // A replacement mission starts a fresh journal: its seats are
            // re-admitted and their connects are published (and recorded)
            // afresh in the new transport, never replayed from the old one.
            connect_seat_history: Vec::new(),
        }
    }

    pub(super) fn record_connect_seat(&mut self, connect: PublishedConnectSeat) {
        self.connect_seat_history.push(connect);
    }

    /// The slice of published connects a newly admitted peer must receive
    /// in its opening queue, in original stamp order, so its journal
    /// applies them at their original target frames exactly like the
    /// incumbents did.
    ///
    /// Guards, each load-bearing:
    /// - Snapshot floor: a connect whose target is before the opening
    ///   snapshot's frame is already reflected in the adopted snapshot
    ///   engine (the client retains queued inputs at or after the
    ///   snapshot frame and treats earlier ones as below its rewind
    ///   horizon), so replaying it would force a spurious snapshot
    ///   reconnect instead of joining the journal.
    /// - Latest connect per seat: a seat admitted more than once (the
    ///   common case is a reconnect publishing a fresh connect)
    ///   replays only its newest connect. Engine application is
    ///   idempotent, and the newest carries the current nickname.
    /// - Joiner's own connect: skipped when the admission that follows
    ///   the opening will publish it live to every writer, including
    ///   the joiner (fresh and parked-reconnect claims). A seat that is
    ///   already simulation-connected is never republished, so its
    ///   connect is replayed like everyone else's.
    /// - A pending snapshot transition suppresses the replay entirely,
    ///   mirroring the cached-`BeginSim` suppression in the opening:
    ///   pending participants rejoin through the replacement mission,
    ///   which publishes its own connects.
    pub(super) fn connect_seat_replay(
        &self,
        joiner_seat: u8,
        snapshot_frame: Option<u32>,
        skip_joiner_connect: bool,
    ) -> Vec<PublishedConnectSeat> {
        if self.transitions.pending().is_some() {
            return Vec::new();
        }
        let floor = snapshot_frame.unwrap_or(0);
        let mut latest: std::collections::HashMap<u8, (usize, PublishedConnectSeat)> =
            std::collections::HashMap::new();
        for (index, connect) in self.connect_seat_history.iter().enumerate() {
            if connect.target_frame < floor {
                continue;
            }
            if skip_joiner_connect && connect.seat == joiner_seat {
                continue;
            }
            latest.insert(connect.seat, (index, connect.clone()));
        }
        let mut replay: Vec<(usize, PublishedConnectSeat)> = latest.into_values().collect();
        replay.sort_by_key(|(index, connect)| (connect.target_frame, connect.server_frame, *index));
        replay.into_iter().map(|(_, connect)| connect).collect()
    }

    /// Publish the seats this session's simulation contains.
    ///
    /// A seat is in it once the transport released it into the mission: the
    /// start barrier has committed (so `BeginSim` was sent to every attached
    /// admitted seat), no snapshot transition is pending (a seat admitted
    /// during one has not been released into either mission), and its writer is
    /// still attached (a detached one cannot be sent the page). Before that,
    /// every admitted peer is still waiting for `BeginSim` — the state the #43
    /// capture found a shared page waiting on — so the mask is the host alone.
    /// A shared page then decides on the host's own outcome instead of waiting
    /// for a seat that cannot see it.
    pub(super) fn publish_session_seats(&self, seats: &robin_engine::multiplayer::SessionSeats) {
        let mut mask = 1u32;
        if self.readiness.begun.is_some() && self.transitions.pending().is_none() {
            for seat in self.sessions.simulation_seats() {
                mask |= 1u32 << *seat;
            }
        }
        seats.publish(mask);
    }
}

/// Publish [`ServerPeers::publish_session_seats`] to the game loop.
///
/// Called after every mutation of the admitted seat set, outside the peer lock:
/// admission (`connect_all_provisional_seats`), release
/// (`release_peer_session`), eviction (every `maybe_begin_sim_locked` caller),
/// the start barrier's release (`retry_begin_sim`, the ready dispatch) and a
/// full-snapshot resynchronization, which drops every seat.
pub(super) fn publish_session_seats(context: &ServerContext) {
    let peers = context.peers.lock();
    peers.publish_session_seats(&context.session_seats);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) enum PeerOwner {
    Native([u8; 32]),
    Browser([u8; 32]),
}

pub(super) fn take_committed_snapshot_transition(
    peers: &mut ServerPeers,
) -> Option<(
    robin_engine::multiplayer::SnapshotTransitionId,
    Vec<(u8, UnboundedSender<NetMsg>)>,
)> {
    let id = peers.transitions.take_completed()?;
    let senders = peers.sessions.detach_all_writers_with_seats();
    Some((id, senders))
}

pub(super) fn retain_transition_peer_for_reconnect(peers: &mut ServerPeers, seat: u8) {
    peers.transitions.retain_for_reconnect(seat);
}

pub(super) fn commit_snapshot_transition(
    context: &ServerContext,
    committed: Option<(
        robin_engine::multiplayer::SnapshotTransitionId,
        Vec<(u8, UnboundedSender<NetMsg>)>,
    )>,
) {
    let Some((id, senders)) = committed else {
        return;
    };
    tracing::info!(
        transition = ?id,
        peers = senders.len(),
        "multiplayer: snapshot transition committed"
    );
    publish_context_continuation(context);
    let mut written = HashMap::new();
    for (seat, _) in &senders {
        written.insert(*seat, Arc::new(tokio::sync::Notify::new()));
    }
    // Install the drain before queueing any frame so a writer that signals
    // immediately is never lost to a not-yet-installed drain.
    *context.commit_drain.lock() = Some(CommitDrain {
        senders: senders.clone(),
        written,
    });
    // A detached peer whose writer queue already closed will resync to
    // the replacement mission through the continuation published above;
    // skipping it must never abort delivery to the remaining peers (or
    // the host) halfway through the commit.
    let mut closed = Vec::new();
    for (seat, sender) in &senders {
        if sender
            .send(NetMsg::CommitSnapshotTransition { id })
            .is_err()
        {
            let seat = *seat;
            tracing::warn!(
                seat,
                transition = ?id,
                "multiplayer: snapshot transition commit writer closed; peer will resync to the replacement mission"
            );
            closed.push(seat);
        }
    }
    // A closed writer can never produce its commit frame: release its
    // bounded drain now instead of stranding it until the deadline.
    for seat in closed {
        notify_commit_frame_written(context, seat);
    }
    if context
        .incoming_tx
        .send(NetEvent::CommitSnapshotTransition { id })
        .is_err()
    {
        tracing::error!(
            transition = ?id,
            "multiplayer: snapshot transition host event channel is closed"
        );
        fail_server(
            context,
            MultiplayerError::ChannelClosed(
                "snapshot transition host event channel is closed".into(),
            ),
        );
    }
    // The detached writer queues are kept open by the drain above until the
    // runtime has seen every seat's commit frame. Dropping them here races the
    // writer and lets the client read `connection lost` instead of the commit
    // (D07 / H36).
    // Every writer is detached until the replacement mission admits its seats
    // again, so no shared page may await one in the meantime.
    publish_session_seats(context);
}

/// Bounded host-side drain state for one committed snapshot transition.
pub(super) struct CommitDrain {
    /// Detached writer queues held open so each peer can finish writing its
    /// commit frame. Released by the runtime after the bounded drain.
    pub(super) senders: Vec<(u8, UnboundedSender<NetMsg>)>,
    /// One signal per seat, fired once its commit frame is on the wire (or the
    /// writer ends). `Notify` stores a permit, so a signal arriving before the
    /// runtime starts awaiting is still observed.
    pub(super) written: HashMap<u8, Arc<tokio::sync::Notify>>,
}

/// Record that a seat can no longer produce a commit frame — either it wrote
/// one, or its connection/writer ended. Wakes the host's bounded drain so a
/// disconnected peer never stalls shutdown.
pub(super) fn notify_commit_frame_written(context: &ServerContext, seat: u8) {
    let guard = context.commit_drain.lock();
    if let Some(drain) = guard.as_ref()
        && let Some(written) = drain.written.get(&seat)
    {
        written.notify_one();
    }
}

/// Wait up to `budget` for every detached writer to report its commit frame
/// written, then release the retained queues. A peer that never writes is
/// released by the deadline — never an unbounded wait.
pub(super) async fn await_commit_frame_drains(context: &ServerContext, budget: Duration) {
    let notifies: Vec<(u8, Arc<tokio::sync::Notify>)> = {
        let guard = context.commit_drain.lock();
        match guard.as_ref() {
            Some(drain) => drain
                .written
                .iter()
                .map(|(seat, written)| (*seat, Arc::clone(written)))
                .collect(),
            None => return,
        }
    };
    for (seat, written) in notifies {
        if tokio::time::timeout(budget, written.notified())
            .await
            .is_err()
        {
            tracing::warn!(
                seat,
                budget_ms = budget.as_millis(),
                "multiplayer: commit frame was not written before the drain deadline; closing endpoint anyway"
            );
        }
    }
    // Closing the retained queues ends the peer writers. Every commit frame
    // is on the wire by now, or the deadline released a dead peer.
    if let Some(drain) = context.commit_drain.lock().take() {
        drop(drain.senders);
    }
}

/// Bounded wait for the peer to close its side after a terminal frame
/// (`ReconnectRequired` or a snapshot commit) was written, before this side
/// closes the connection.
///
/// Writing a frame only buffers it in the local QUIC stack; closing the
/// connection immediately after can discard buffered-but-undelivered stream
/// data — the issued `ReconnectRequired` reason was lost exactly that way.
/// The peer is the only side that can know the frame arrived, and its
/// session handler closes its connection as soon as it consumes a terminal
/// frame, so waiting for that close (after the caller finishes the send
/// stream, making delivery reliable up to it) proves the frame landed. A
/// peer that never closes is released at the deadline and the caller closes
/// anyway, mirroring [`await_commit_frame_drains`].
/// Returns whether the peer closed within the budget.
pub(super) async fn await_peer_close_before_close(
    peer_closed: impl std::future::Future<Output = iroh::endpoint::ConnectionError>,
    budget: Duration,
) -> bool {
    match tokio::time::timeout(budget, peer_closed).await {
        Ok(_) => true,
        Err(_) => {
            tracing::warn!(
                budget_ms = budget.as_millis(),
                "multiplayer: peer did not close after terminal frame before drain deadline; closing anyway"
            );
            false
        }
    }
}

/// Host monotonic milliseconds. Every barrier deadline is expressed in this
/// clock so tests can advance it without sleeping.
pub(super) fn elapsed_ms(context: &ServerContext) -> u64 {
    u64::try_from(context.started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn maybe_begin_sim_locked(
    peers: &mut ServerPeers,
    now_ms: u64,
) -> Result<Option<(u32, u64, Vec<UnboundedSender<NetMsg>>)>, MultiplayerError> {
    if peers.transitions.pending().is_some() {
        return Ok(None);
    }
    let decision = peers.readiness.candidate(
        now_ms,
        peers.sessions.expected_players(),
        peers.sessions.readiness(),
    );
    let begin_frame = match decision {
        ReadyDecision::Wait => return Ok(None),
        ReadyDecision::Begin(frame) => frame,
        ReadyDecision::Expired => {
            let evicted = peers.sessions.evict_unready_seats();
            tracing::warn!(
                evicted = ?evicted,
                budget_ms = READY_BUDGET_MS,
                waited_ms = peers.readiness.waited_ms(now_ms),
                "multiplayer: ready barrier expired; evicting peers that never became ready"
            );
            peers
                .readiness
                .forced_frame(peers.sessions.readiness())
                .expect("the host frame exists whenever the barrier is evaluated")
        }
    };
    let start_epoch_ms = try_current_epoch_ms()?.checked_add(500).ok_or_else(|| {
        MultiplayerError::LocalState(
            "multiplayer BeginSim timestamp exceeds the u64 Unix range".into(),
        )
    })?;
    let senders = peers
        .sessions
        .senders()
        .map(|(_, sender)| sender)
        .cloned()
        .collect();
    peers.readiness.commit(begin_frame, start_epoch_ms);
    Ok(Some((begin_frame, start_epoch_ms, senders)))
}

/// Per-session context shared by every server task.
pub(super) struct ServerContext {
    pub(super) _campaign_lease: CampaignServerLease,
    pub(super) campaign: Arc<CampaignTransportState>,
    // Outermost lock: each synchronous protocol event is atomic relative to
    // claim/release/writer detachment. Never hold it across an await.
    pub(super) session_dispatch: Mutex<()>,
    pub(super) peers: Mutex<ServerPeers>,
    pub(super) incoming_tx: Sender<NetEvent>,
    pub(super) host_nickname: String,
    pub(super) mission_id: String,
    pub(super) mission_seed: u64,
    pub(super) sim_config: robin_engine::engine::SimConfig,
    pub(super) host_endpoint_id: EndpointId,
    pub(super) session_id: MultiplayerSessionId,
    pub(super) continued_session: bool,
    /// Decision D-a: when this host publishes browser join links, fresh
    /// seats require a ticket; known-owner reconnects are unaffected. Hosts
    /// that never publish links stay open-connect by explicit configuration.
    pub(super) invite_required: bool,
    pub(super) relay_url: Mutex<Option<iroh::RelayUrl>>,
    pub(super) speech_timing_locale: Option<String>,
    pub(super) frame_cursor: FrameCursor,
    pub(super) initial_snapshot: InitialSnapshot,
    /// Lazy-encode request channel for `initial_snapshot`: handshakes bump
    /// it, the host game loop encodes on its next tick. See
    /// `robin_engine::multiplayer::InitialSnapshotSignal`.
    pub(super) initial_snapshot_signal: Arc<robin_engine::multiplayer::InitialSnapshotSignal>,
    /// The game loop's sealed level-assets digest for this mission,
    /// carried on every opening `InitialSnapshot`. Sealed before the
    /// first snapshot publish; an opening snapshot never goes out
    /// without it.
    pub(super) assets_digest: AssetsDigestSlot,
    /// The game loop's seat mask: this session's simulation, published on every
    /// change so a shared page never awaits a seat that is not in it.
    pub(super) session_seats: robin_engine::multiplayer::SessionSeats,
    pub(super) content: Option<HostedModContent>,
    pub(super) cancellation: Arc<AtomicBool>,
    pub(super) shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub(super) host_left: AtomicBool,
    pub(super) connections: Mutex<std::collections::HashMap<u8, iroh::endpoint::Connection>>,
    /// Pre-seat admission slots (`admission_permits_for(expected_players)`),
    /// acquired at accept and released at the seat claim handoff or on any
    /// drop of the owning task's `AdmissionGuard`.
    pub(super) admission_semaphore: Arc<tokio::sync::Semaphore>,
    /// Remote endpoint ids with an admission currently in flight (one per
    /// endpoint; see `AdmissionGuard::register_endpoint`).
    pub(super) admissions_in_flight: Arc<Mutex<HashSet<PeerOwner>>>,
    /// Writers detached at commit, held open until every commit frame is
    /// written (or the bounded drain deadline fires) before endpoint close.
    pub(super) commit_drain: Mutex<Option<CommitDrain>>,
    /// Monotonic anchor for barrier deadlines. Never serialized; deadlines
    /// stored in peer state are elapsed milliseconds from this instant.
    pub(super) started: std::time::Instant,
}

pub(super) fn fail_server(context: &ServerContext, error: MultiplayerError) {
    if !context.cancellation.swap(true, Ordering::AcqRel) {
        let _ = context
            .incoming_tx
            .send(NetEvent::Fatal(NetFatal::new(error)));
    }
    let _ = context.shutdown_tx.send(true);
}

/// Start with an explicit identity key and a throwaway campaign. Tests use
/// this to avoid touching the per-install on-disk identity; production hosting
/// uses [`start_server_in_campaign`].
#[cfg(test)]
pub(in crate::multiplayer) fn start_server_with_key(
    key: SecretKey,
    config: ServerConfig,
    channels: ServerChannels,
    content: Option<HostedModContent>,
) -> std::io::Result<ServerHandle> {
    // The campaign owns the endpoint for its whole lifetime. Test callers do
    // not hold one, so keep this throwaway campaign alive for the process.
    let campaign = Box::leak(Box::new(MultiplayerCampaignSession::default()));
    start_server_inner(campaign, key, config, channels, content)
}

/// Immutable identity and admission policy for one hosted mission.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServerConfig {
    pub host_nickname: String,
    pub mission_id: String,
    pub mission_seed: u64,
    pub sim_config: robin_engine::engine::SimConfig,
    pub speech_timing_locale: Option<String>,
    pub expected_players: u32,
    pub browser_join_enabled: bool,
}

/// The transport-side ends of one mission's game-loop channels. The matching
/// ends stay in the [`NetChannels`](crate::multiplayer::NetChannels) created
/// alongside them by [`NetChannels::new_server`](crate::multiplayer::NetChannels::new_server).
///
/// Not serde: these are live channel ends and shared slots, not data.
pub struct ServerChannels {
    /// Events the server publishes to the game loop.
    pub incoming_tx: Sender<NetEvent>,
    /// Messages the game loop queues for broadcast.
    pub outgoing_rx: Receiver<NetOutbound>,
    /// The game loop's current simulation frame.
    pub frame_cursor: FrameCursor,
    /// Latest full snapshot handed to joining peers.
    pub initial_snapshot: InitialSnapshot,
    /// Lazy-encode signal for `initial_snapshot`, shared with the game loop.
    pub initial_snapshot_signal: Arc<robin_engine::multiplayer::InitialSnapshotSignal>,
    /// Sealed level-assets digest slot for `initial_snapshot`, shared with
    /// the game loop.
    pub assets_digest: AssetsDigestSlot,
    /// The seats in the game loop's simulation, which a shared page may await.
    pub session_seats: robin_engine::multiplayer::SessionSeats,
}

impl crate::multiplayer::NetChannels {
    /// [`NetChannels::new`](Self::new) with the transport-side ends bundled
    /// for [`start_server_in_campaign`].
    pub fn new_server() -> (Self, ServerChannels) {
        let (channels, incoming_tx, outgoing_rx, frame_cursor, initial_snapshot) = Self::new();
        let session_seats = channels.session_seats().clone();
        let initial_snapshot_signal = channels.initial_snapshot_signal();
        let assets_digest = channels.assets_digest_slot();
        (
            channels,
            ServerChannels {
                incoming_tx,
                outgoing_rx,
                frame_cursor,
                initial_snapshot,
                initial_snapshot_signal,
                assets_digest,
                session_seats,
            },
        )
    }
}

/// Start a mission transport within an explicitly owned campaign.
pub fn start_server_in_campaign(
    campaign: &MultiplayerCampaignSession,
    config: ServerConfig,
    channels: ServerChannels,
    content: Option<HostedModContent>,
) -> std::io::Result<ServerHandle> {
    start_server_inner(
        campaign,
        game_secret_key().map_err(std::io::Error::other)?,
        config,
        channels,
        content,
    )
}

pub(super) fn start_server_inner(
    campaign: &MultiplayerCampaignSession,
    key: SecretKey,
    config: ServerConfig,
    channels: ServerChannels,
    content: Option<HostedModContent>,
) -> std::io::Result<ServerHandle> {
    let ServerConfig {
        host_nickname,
        mission_id,
        mission_seed,
        sim_config,
        speech_timing_locale,
        expected_players,
        browser_join_enabled,
    } = config;
    // Unpacked before the first fallible step, so every channel end is moved
    // or dropped at exactly the points the former by-value parameters were.
    let ServerChannels {
        incoming_tx,
        outgoing_rx,
        frame_cursor,
        initial_snapshot,
        initial_snapshot_signal,
        assets_digest,
        session_seats,
    } = channels;
    let campaign_lease = campaign.reserve_server()?;
    robin_engine::multiplayer::validate_display_name(&host_nickname)
        .map_err(std::io::Error::other)?;
    robin_engine::multiplayer::validate_mission_id(&mission_id).map_err(std::io::Error::other)?;
    if !(1..=crate::multiplayer::MAX_MULTIPLAYER_PLAYERS).contains(&expected_players) {
        return Err(std::io::Error::other(format!(
            "multiplayer expected-player count must be between 1 and {}, got {expected_players}",
            crate::multiplayer::MAX_MULTIPLAYER_PLAYERS
        )));
    }
    let host_endpoint_id = key.public();
    if let Some(content) = &content {
        if content.validated.package.manifest.mission_basename != mission_id {
            return Err(std::io::Error::other(format!(
                "hosted full mod contains mission `{}`, but server announces `{mission_id}`",
                content.validated.package.manifest.mission_basename
            )));
        }
        content
            .offer(host_endpoint_id.to_string())
            .map_err(std::io::Error::other)?;
    }
    let continuation =
        pending_host_session_continuation(campaign.state(), host_endpoint_id, expected_players)
            .map_err(std::io::Error::other)?;
    let session_id = continuation.as_ref().map_or_else(
        || MultiplayerSessionId(SecretKey::generate().to_bytes()),
        |continuation| continuation.session_id,
    );
    // Decision D-a: publishing browser join links makes the session
    // invite-required for fresh seats. A continued session inherits the
    // policy its original transport published under.
    let invite_required = continuation
        .as_ref()
        .map_or(browser_join_enabled, |continuation| {
            continuation.invite_required
        });
    let handle_key = key.clone();
    let handle_mission_id = mission_id.clone();
    let cancellation = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (bridge_thread, outgoing_async_rx) = spawn_outgoing_bridge(
        "mp-server-outgoing-bridge",
        outgoing_rx,
        Arc::clone(&cancellation),
    )?;

    // One endpoint for the whole campaign. The first mission binds it; every
    // later mission reuses the same id/address and only rotates dispatch.
    let campaign_state = Arc::clone(campaign.state());
    let (endpoint_id, endpoint_addr, dispatch) = {
        let mut slot = campaign_state.endpoint.lock();
        match slot.as_ref() {
            Some(existing) => {
                if let Some(continuation) = &continuation {
                    assert_eq!(
                        continuation.host_endpoint_id, existing.endpoint_id,
                        "campaign continuation belongs to a different host endpoint"
                    );
                }
                (
                    existing.endpoint_id,
                    existing.endpoint_addr.clone(),
                    Arc::clone(&existing.dispatch),
                )
            }
            None => {
                if continuation.is_some() {
                    // A decoded campaign has no live endpoint; never invent one.
                    cancellation.store(true, Ordering::Release);
                    let _ = shutdown_tx.send(true);
                    let _ = bridge_thread.join();
                    return Err(std::io::Error::other(
                        "decoded campaign has no live multiplayer endpoint",
                    ));
                }
                let dispatch: Arc<Mutex<Option<Arc<ServerContext>>>> = Arc::new(Mutex::new(None));
                let (id, addr, thread, campaign_shutdown_tx) = bind_campaign_endpoint(
                    key.clone(),
                    None,
                    browser_join_enabled,
                    Arc::clone(&dispatch),
                )
                .map_err(std::io::Error::other)?;
                *slot = Some(CampaignEndpoint {
                    endpoint_id: id,
                    endpoint_addr: addr.clone(),
                    dispatch: Arc::clone(&dispatch),
                    shutdown_tx: campaign_shutdown_tx,
                    runtime_thread: Some(thread),
                });
                (id, addr, dispatch)
            }
        }
    };

    let context = Arc::new(ServerContext {
        _campaign_lease: campaign_lease,
        campaign: Arc::clone(campaign.state()),
        session_dispatch: Mutex::new(()),
        peers: Mutex::new(continuation.as_ref().map_or_else(
            || ServerPeers::new(expected_players.max(1)),
            ServerPeers::from_continuation,
        )),
        incoming_tx,
        host_nickname,
        mission_id,
        mission_seed,
        sim_config,
        host_endpoint_id,
        session_id,
        continued_session: continuation.is_some(),
        invite_required,
        host_left: AtomicBool::new(false),
        connections: Mutex::new(std::collections::HashMap::new()),
        admission_semaphore: Arc::new(tokio::sync::Semaphore::new(admission_permits_for(
            expected_players,
        ))),
        admissions_in_flight: Arc::new(Mutex::new(HashSet::new())),
        commit_drain: Mutex::new(None),
        relay_url: Mutex::new(
            endpoint_addr
                .relay_urls()
                .next()
                .cloned()
                .or_else(|| continuation.as_ref().and_then(|c| c.relay_url.clone())),
        ),
        speech_timing_locale,
        frame_cursor,
        initial_snapshot,
        initial_snapshot_signal,
        assets_digest,
        session_seats,
        content,
        cancellation: Arc::clone(&cancellation),
        shutdown_tx: shutdown_tx.clone(),
        started: std::time::Instant::now(),
    });
    // The session starts with its host alone in the simulation: no peer has
    // been released into it, so no shared page may await one.
    publish_session_seats(&context);

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            cancellation.store(true, Ordering::Release);
            let _ = shutdown_tx.send(true);
            let _ = bridge_thread.join();
            return Err(std::io::Error::other(MultiplayerError::transport(
                "build tokio runtime",
                error,
            )));
        }
    };
    let cancellation_for_thread = Arc::clone(&cancellation);
    let runtime_thread = match install_mission_dispatch(
        &dispatch,
        Arc::clone(&context),
        thread::Builder::new().name("mp-server".into()).spawn({
            let context = Arc::clone(&context);
            move || {
                rt.block_on(run_mission_runtime(context, outgoing_async_rx, shutdown_rx));
                cancellation_for_thread.store(true, Ordering::Release);
            }
        }),
    ) {
        Ok(handle) => handle,
        Err(error) => {
            cancellation.store(true, Ordering::Release);
            let _ = shutdown_tx.send(true);
            let _ = bridge_thread.join();
            return Err(error);
        }
    };

    // Only successful startup consumes the handoff. Validation, thread or
    // endpoint failures leave it available for an explicit retry.
    *campaign.state().continuation.lock() = None;
    tracing::info!(
        endpoint_id = %endpoint_id,
        seed = mission_seed,
        "multiplayer server listening on iroh"
    );

    Ok(ServerHandle {
        local_seat: PlayerId::HOST,
        mission_seed,
        session_id,
        endpoint_id,
        endpoint_addr,
        host_key: handle_key,
        mission_id: handle_mission_id,
        context,
        preserve_on_shutdown: false,
        cancellation,
        shutdown_tx,
        runtime_thread: Some(runtime_thread),
        bridge_thread: Some(bridge_thread),
        dispatch,
    })
}

/// Per-mission runtime on the campaign-owned endpoint. Owns only the outgoing
/// pump, the barrier watchdog and the shutdown/commit-drain lifecycle. The
/// socket and accept loop belong to the campaign and stay bound across mission
/// rotation, so a joiner's frozen connect string remains valid (D07 / H36).
pub(super) async fn run_mission_runtime(
    context: Arc<ServerContext>,
    outgoing_async_rx: UnboundedReceiver<NetOutbound>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut pump = tokio::spawn(run_server_outgoing_pump(
        Arc::clone(&context),
        outgoing_async_rx,
    ));
    let watchdog = tokio::spawn(run_barrier_watchdog(Arc::clone(&context)));

    let pump_result = tokio::select! {
        _ = shutdown_rx.wait_for(|stop| *stop) => None,
        result = &mut pump => Some(result),
    };
    let pump_finished = pump_result.is_some();
    if let Some(result) = pump_result {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                context.cancellation.store(true, Ordering::Release);
                let _ = context
                    .incoming_tx
                    .send(NetEvent::Fatal(NetFatal::new(error)));
            }
            Err(error) => {
                context.cancellation.store(true, Ordering::Release);
                let _ = context.incoming_tx.send(NetEvent::Fatal(NetFatal::new(
                    MultiplayerError::transport("multiplayer server outgoing pump failed", error),
                )));
            }
        }
    }
    if context.host_left.load(Ordering::Acquire) {
        for connection in context.connections.lock().values() {
            connection.close(
                crate::multiplayer::client_session::HOST_LEFT_CLOSE_CODE.into(),
                b"The host has left the game.",
            );
        }
    }
    // Drain every seat's commit frame before this mission's dispatch ends. The
    // endpoint stays bound for the replacement mission (D07 / H36).
    await_commit_frame_drains(&context, COMMIT_FRAME_DRAIN_TIMEOUT).await;
    watchdog.abort();
    let _ = watchdog.await;
    if !pump_finished {
        pump.abort();
        let _ = pump.await;
    }
    tracing::info!("multiplayer mission runtime stopped");
}

pub(super) fn publish_connect_seats(context: &ServerContext, seats: Vec<(u8, String)>) {
    for (seat, nickname) in seats {
        let now = context.frame_cursor.load(Ordering::Relaxed);
        let target = now.saturating_add(INPUT_DELAY_FRAMES);
        let input = PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::ConnectSeat {
                player_id: PlayerId(seat),
                nickname,
            },
        );
        // Record the exact publication before broadcasting it: a peer
        // admitted after this broadcast never receives it live, so its
        // opening replay (see `connect_seat_replay`) is the only copy it
        // will ever see. Recording under the same session-dispatch
        // authority as the broadcast keeps history and wire in lockstep.
        context
            .peers
            .lock()
            .record_connect_seat(PublishedConnectSeat {
                seat,
                server_frame: now,
                origin_frame: now,
                target_frame: target,
                input: input.clone(),
            });
        broadcast_input(context, now, now, target, input);
    }
}

pub(super) fn retry_begin_sim(context: &ServerContext) {
    let begin = {
        let mut peers = context.peers.lock();
        maybe_begin_sim_locked(&mut peers, elapsed_ms(context))
    };
    match begin {
        Ok(begin) => announce_begin_sim(context, begin),
        Err(error) => {
            tracing::error!(%error, "multiplayer ready barrier could not produce a start time");
            fail_server(context, error);
            return;
        }
    }
    // Releasing the barrier puts every admitted peer into the simulation; an
    // expiry instead evicts the peers that never became ready.
    publish_session_seats(context);
}

/// Release newly connected seats into simulation: replay the cached start
/// barrier to them, or try to release the barrier if it has not begun yet.
pub(super) fn finish_seat_connections(context: &ServerContext, seats: &[u8]) {
    let cached_begin = {
        let peers = context.peers.lock();
        if peers.transitions.pending().is_some() {
            return;
        }
        peers.readiness.begun.map(|(frame, start_epoch_ms)| {
            let senders = seats
                .iter()
                .filter_map(|seat| peers.sessions.sender(seat).cloned())
                .collect::<Vec<_>>();
            (frame, start_epoch_ms, senders)
        })
    };
    let Some((frame, start_epoch_ms, senders)) = cached_begin else {
        retry_begin_sim(context);
        return;
    };
    let snapshot_frame = context
        .initial_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|(frame, _)| *frame);
    let begin_frame = snapshot_frame.map_or(frame, |snapshot_frame| snapshot_frame.max(frame));
    let begin_start_epoch_ms = if begin_frame != frame {
        match try_current_epoch_ms()
            .map_err(MultiplayerError::from)
            .and_then(|now| {
                now.checked_add(100).ok_or_else(|| {
                    MultiplayerError::LocalState(
                        "multiplayer seat connection timestamp exceeds the u64 Unix range".into(),
                    )
                })
            }) {
            Ok(start_epoch_ms) => start_epoch_ms,
            Err(error) => {
                tracing::error!(%error, "seat connection could not produce a start time");
                fail_server(context, error);
                return;
            }
        }
    } else {
        start_epoch_ms
    };
    for sender in senders {
        server_dispatch::queue_cached_begin(&sender, begin_frame, begin_start_epoch_ms);
    }
}

pub(super) fn connect_all_provisional_seats(context: &ServerContext) {
    let seats = {
        let mut peers = context.peers.lock();
        // Authentication can finish while the host is still loading a save.
        // Seat commands must use the restored timeline, never the default cursor.
        if peers.readiness.host_frame.is_none() {
            return;
        }
        peers.sessions.admit_provisional_sessions()
    };
    let connected_seats = seats.iter().map(|(seat, _)| *seat).collect::<Vec<_>>();
    publish_connect_seats(context, seats);
    finish_seat_connections(context, &connected_seats);
    // A seat admitted after the mission began is in its simulation as soon as
    // the cached `BeginSim` is queued for it; a seat admitted before it is not,
    // and `publish_session_seats` keeps it out until the barrier releases.
    publish_session_seats(context);
}

/// Poll every bounded barrier so a peer that stops answering cannot freeze
/// the session.
///
/// Snapshot transitions expire into eviction plus a commit for the peers that
/// remain; the ready barrier expires into eviction plus a start for the peers
/// that loaded; parked seat reservations expire at their TTL (decision D-b),
/// freeing the seat number. All are no-ops on a tick where nothing is pending,
/// so one ticker serves all. Eviction is safe because an evicted seat keeps
/// its authenticated owner and re-admits from an authoritative snapshot.
async fn run_barrier_watchdog(context: Arc<ServerContext>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if context.cancellation.load(Ordering::Acquire) {
            return;
        }
        let (committed, begin) = {
            let mut peers = context.peers.lock();
            let now_ms = elapsed_ms(&context);
            // Decision D-b: parked reservations older than the TTL expire
            // here, on the existing watchdog cadence, freeing their seat
            // numbers for reuse by fresh claims.
            let expired_seats = peers
                .sessions
                .expire_parked_seats_at(i64::try_from(now_ms).unwrap_or(i64::MAX));
            if !expired_seats.is_empty() {
                tracing::warn!(
                    expired = ?expired_seats,
                    ttl_ms = PARKED_SEAT_BUDGET_MS,
                    "multiplayer: parked seat reservations expired; seat numbers are reusable"
                );
            }
            if let Some(expired) = peers.transitions.expire(now_ms) {
                tracing::warn!(
                    transition = ?expired.id,
                    evicted = ?expired.evicted,
                    waited_ms = expired.waited_ms,
                    payload_bytes = expired.payload_bytes,
                    "multiplayer: evicted unresponsive peers from snapshot transition"
                );
            }
            let committed = take_committed_snapshot_transition(&mut peers);
            // The replacement mission resets readiness; evaluating it in the
            // same tick would start the old state for the new transport.
            let begin = if committed.is_some() {
                Ok(None)
            } else {
                maybe_begin_sim_locked(&mut peers, now_ms)
            };
            (committed, begin)
        };
        if committed.is_some() {
            commit_snapshot_transition(&context, committed);
        }
        match begin {
            Ok(begin) => announce_begin_sim(&context, begin),
            Err(error) => {
                tracing::error!(%error, "multiplayer ready barrier could not produce a start time");
                fail_server(&context, error);
                return;
            }
        }
        // Expiry evicts the seats that never became ready; the commit above
        // ends the generation, so the replacement mission starts with its host
        // alone. Both are changes to the simulation's seat set.
        publish_session_seats(&context);
    }
}

pub(super) async fn handle_incoming_peer(
    context: Arc<ServerContext>,
    incoming: iroh::endpoint::Incoming,
    mut admission: AdmissionGuard,
) -> Result<(), MultiplayerError> {
    let conn = tokio::time::timeout(HANDSHAKE_FRAME_TIMEOUT, incoming)
        .await
        .map_err(|_| MultiplayerError::Handshake("peer QUIC handshake timed out".into()))?
        .map_err(|e| MultiplayerError::transport("peer connecting", e))?;
    let remote_id = conn.remote_id();
    let peer_id = remote_id.to_string();
    tracing::info!(peer = %peer_id, "incoming connection");

    let (mut send, mut recv) = tokio::time::timeout(HANDSHAKE_FRAME_TIMEOUT, conn.accept_bi())
        .await
        .map_err(|_| {
            MultiplayerError::Handshake(
                "peer did not open a game stream before handshake timeout".into(),
            )
        })?
        .map_err(|e| MultiplayerError::transport("accept peer stream", e))?;

    // One in-flight admission per remote endpoint: a second concurrent
    // admission from the same endpoint is refused here, before it can spend
    // a second slot on the content-decision wait.
    if let Err(error) = admission.register_endpoint(PeerOwner::Native(*remote_id.as_bytes())) {
        reject_opening(&mut send, &error.to_string()).await;
        // Finish after the queued Reject so the drop below cannot reset the
        // stream before the frame reaches the peer.
        let _ = send.finish();
        return Err(error);
    }

    // Receive Hello.  Reject anything else.
    let (nickname, browser_auth) = match read_frame_bounded_with_timeout(
        &mut recv,
        InboundFramePolicy::ClientHello,
        HANDSHAKE_FRAME_TIMEOUT,
        "client Hello",
    )
    .await?
    {
        Some(NetMsg::Hello {
            protocol_version,
            nickname,
            browser_auth,
        }) => {
            if protocol_version != NET_PROTOCOL_VERSION {
                let reason = format!(
                    "protocol mismatch (peer={protocol_version}, server={NET_PROTOCOL_VERSION})"
                );
                reject_opening(&mut send, &reason).await;
                return Err(MultiplayerError::Handshake(reason.into()));
            }
            (nickname, browser_auth)
        }
        Some(other) => {
            let reason = format!("expected Hello, got {other:?}");
            reject_opening(&mut send, &reason).await;
            return Err(MultiplayerError::Handshake(reason.into()));
        }
        None => {
            return Err(MultiplayerError::Handshake(
                "connection closed before Hello".into(),
            ));
        }
    };

    let owner = match authenticate_peer(&context, remote_id, browser_auth.as_ref()) {
        Ok(owner) => owner,
        Err(error) => {
            // The wire rejection carries the reason as text.
            reject_opening(&mut send, &error.to_string()).await;
            return Err(error);
        }
    };
    if let Some(content) = &context.content {
        let joining = admit_distributed_mod(
            &mut send,
            &mut recv,
            content,
            context.host_endpoint_id.to_string(),
            CONTENT_DECISION_TIMEOUT,
        )
        .await?;
        if !joining {
            conn.close(CLOSE_GRACEFUL.into(), b"content prepared");
            return Ok(());
        }
    }

    let (seat_claim, mut write_rx) =
        match prepare_peer_session(&context, owner, &nickname, browser_auth.is_some()) {
            Ok(prepared) => prepared,
            Err(error) => {
                reject_opening(&mut send, &error.to_string()).await;
                return Err(error);
            }
        };
    // The seat is claimed: the admission slot hands off to the seat limits
    // and is released here on the success path. Every other exit from this
    // function drops the guard instead (reject, decision timeout,
    // disconnect, panic or task abort).
    drop(admission);
    let session_generation = seat_claim.generation;
    let assigned_seat = PlayerId(seat_claim.seat);
    context
        .connections
        .lock()
        .insert(assigned_seat.0, conn.clone());

    // Writer half: drain the peer's queue onto the stream.  Reader
    // half: every Input received gets stamped with the peer's
    // assigned seat (defensive — the client tags its own outgoing
    // too, but we don't trust the wire) and a target frame derived
    // from the server's current sim frame at receive time, before
    // broadcasting.  Both halves run in this task via `select!` so
    // either side ending tears the peer down.
    // A terminal frame (`ReconnectRequired`, or a commit whose drain the
    // mission runtime has already released) must reach the peer before this
    // side closes the connection; see `await_peer_close_before_close`.
    let terminal_frame_written = Arc::new(AtomicBool::new(false));
    let result = {
        let writer = async {
            while let Some(msg) = write_rx.recv().await {
                let is_commit = matches!(&msg, NetMsg::CommitSnapshotTransition { .. });
                let is_reconnect_required = matches!(&msg, NetMsg::ReconnectRequired { .. });
                write_frame(&mut send, &msg).await?;
                if is_commit {
                    notify_commit_frame_written(&context, assigned_seat.0);
                }
                if is_commit || is_reconnect_required {
                    terminal_frame_written.store(true, Ordering::Release);
                }
            }
            // Queue closed: seat was dropped (shutdown or cleanup).
            Ok::<(), MultiplayerError>(())
        };
        let reader = run_server_peer_reader(&context, assigned_seat, session_generation, &mut recv);
        drive_server_peer_io(reader, writer, TERMINAL_WRITER_DRAIN_TIMEOUT).await
    };

    // A writer that ended without a commit frame still releases the host's
    // bounded drain: nothing more can be delivered on this connection.
    notify_commit_frame_written(&context, assigned_seat.0);
    release_peer_session(&context, assigned_seat, owner, session_generation);
    if terminal_frame_written.load(Ordering::Acquire) {
        // The writer queue is drained and every frame up to the terminal one
        // is buffered on the stream. Finish it so delivery is reliable, then
        // let the bounded drain prove the peer consumed the terminal frame
        // (its honest client closes the connection right after) before
        // closing our side; a peer that never closes is released at the
        // deadline, exactly like the commit-frame drain.
        let _ = send.finish();
        await_peer_close_before_close(conn.closed(), COMMIT_FRAME_DRAIN_TIMEOUT).await;
    }
    conn.close(CLOSE_GRACEFUL.into(), b"session over");

    result
}

/// How long a handshake waits for the host game loop to encode a fresh
/// snapshot after [`wait_for_initial_snapshot`] requests one. The loop
/// services requests on its next tick (40 ms at 25 Hz) plus one encode;
/// the bound only fires when the loop is not ticking (long modal block,
/// shutdown), in which case the last encoded pair is sent instead.
const INITIAL_SNAPSHOT_REQUEST_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Request a freshly encoded host snapshot for a handshaking peer and wait
/// (bounded, polling) until the game loop satisfies the request. The game
/// loop owns the engine and encodes on its own thread outside the snapshot
/// mutex, so this never blocks on — or performs — an encode itself; it
/// only holds the snapshot mutex briefly per poll. On timeout or shutdown
/// the latest encoded pair (if any) is returned unchanged, preserving the
/// previous behaviour for peers that arrive before the first publish.
pub(super) fn wait_for_initial_snapshot(context: &ServerContext) -> Option<(u32, Vec<u8>)> {
    let generation = context.initial_snapshot_signal.request_encode();
    let deadline = std::time::Instant::now() + INITIAL_SNAPSHOT_REQUEST_TIMEOUT;
    // Recover the slot if a prior holder panicked instead of silently
    // skipping the snapshot send.
    let clone_slot = |context: &ServerContext| {
        context
            .initial_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    loop {
        let encoded_frame = context
            .initial_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(frame, _)| *frame);
        if context
            .initial_snapshot_signal
            .snapshot_ready(generation, encoded_frame)
        {
            // Revalidate against the exact pair about to be served: a
            // same-frame invalidation/re-anchor may have landed between
            // the frame read above and this clone. If the cloned pair is
            // no longer ready, keep waiting for the servicing mark's
            // re-encode (the deadline/shutdown exits below still bound
            // the wait and fall back to the latest pair).
            let served = clone_slot(context);
            if context
                .initial_snapshot_signal
                .snapshot_ready(generation, served.as_ref().map(|(frame, _)| *frame))
            {
                return served;
            }
            tracing::debug!(
                "initial snapshot invalidated between readiness check and serve; waiting for re-encode"
            );
        }
        if context.cancellation.load(Ordering::Acquire) {
            tracing::debug!("initial snapshot wait abandoned on transport shutdown");
            break;
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                encoded_frame,
                dirty_frame = ?context.initial_snapshot_signal.dirty_frame(),
                "timed out waiting for the game loop to encode a fresh initial \
                 snapshot; sending the latest encoded pair"
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    clone_slot(context)
}

/// Claim, opening queue publication and admission are one authority operation.
/// All network I/O happens later in the peer task's writer.
pub(super) fn prepare_peer_session(
    context: &ServerContext,
    owner: PeerOwner,
    nickname: &str,
    ticket_authenticated: bool,
) -> Result<(SeatClaim, UnboundedReceiver<NetMsg>), MultiplayerError> {
    // A connection that was in flight when shutdown retired this generation
    // must not claim a seat on a mission whose accept loop is already closed
    // to new admissions. Live generations are unaffected (H17 reconnect).
    if context.cancellation.load(Ordering::Acquire) {
        return Err(MultiplayerError::LocalState(
            "mission transport is shutting down".into(),
        ));
    }
    let _authority = context.session_dispatch.lock();
    // Claim/reclaim a seat by authenticated owner, never by editable nickname.
    let seat_claim = {
        let mut p = context.peers.lock();
        // Expire under the authority lock, before the known-owner and
        // fresh-claim decisions: a reservation the watchdog has not swept
        // yet must not resurrect an expired owner or hide a freed seat.
        let expired_seats = p
            .sessions
            .expire_parked_seats_at(i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX));
        if !expired_seats.is_empty() {
            tracing::warn!(
                expired = ?expired_seats,
                ttl_ms = PARKED_SEAT_BUDGET_MS,
                "multiplayer: parked seat reservations expired; seat numbers are reusable"
            );
        }
        let returning_seat = p.sessions.owner_seat(owner);
        if context.invite_required && returning_seat.is_none() && !ticket_authenticated {
            return Err(invite_required_rejection());
        }
        if let Some(transition) = p.transitions.pending()
            && !returning_seat.is_some_and(|seat| transition.awaiting.contains(&seat))
        {
            return Err(MultiplayerError::Handshake(
                "host is changing missions; only pending participants may reconnect".into(),
            ));
        }
        let (write_tx, write_rx) = unbounded_channel::<NetMsg>();
        p.sessions
            .claim_seat(owner, nickname, write_tx)
            .map(|claim| (claim, write_rx))
    };
    let (seat_claim, write_rx) = seat_claim?;
    let assigned_seat_u8 = seat_claim.seat;
    let session_generation = seat_claim.generation;
    let assigned_seat = PlayerId(assigned_seat_u8);
    tracing::debug!(
        seat = assigned_seat_u8,
        generation = session_generation,
        kind = ?seat_claim.kind,
        "multiplayer peer claimed seat"
    );

    // Queue Welcome for this peer.  Goes through the writer queue so
    // the writer task is the only thing that touches the outbound
    // half of the stream.  If the host has cached an initial-state
    // snapshot we follow up with that — mid-mission joiners adopt it
    // instead of trying to reproduce engine init from seed alone.
    let writer_closed = |message: &'static str| MultiplayerError::ChannelClosed(message.into());
    let opening_result = (|| -> Result<(), MultiplayerError> {
        // Request the fresh encode before taking the peers lock: the game
        // loop satisfies it on its next tick without needing either server
        // lock, and the peers lock stays uncontended while waiting. The
        // writer queue still sees Welcome queued before the snapshot.
        let snapshot = wait_for_initial_snapshot(context);
        // An opening snapshot must carry the sealed assets digest. The
        // game loop seals before its first publish, so a present snapshot
        // with no sealed digest is a host programming error: fail the
        // opening (the caller releases the claimed seat) instead of
        // inventing an identity for the wire.
        let assets_digest = if snapshot.is_some() {
            let sealed = *context
                .assets_digest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(sealed.ok_or_else(|| {
                MultiplayerError::LocalState(
                    "host has not sealed its level assets digest before sending an initial snapshot"
                        .into(),
                )
            })?)
        } else {
            None
        };
        let p = context.peers.lock();
        {
            let sender = p.sessions.sender(&assigned_seat_u8).ok_or_else(|| {
                MultiplayerError::LocalState(
                    format!("claimed peer {assigned_seat:?} has no writer for Welcome").into(),
                )
            })?;
            sender
                .send(NetMsg::Welcome {
                    your_seat: assigned_seat,
                    session_id: context.session_id,
                    mission_id: context.mission_id.clone(),
                    mission_seed: context.mission_seed,
                    sim_config: context.sim_config,
                    speech_timing_locale: context.speech_timing_locale.clone(),
                    host_nickname: context.host_nickname.clone(),
                })
                .map_err(|_| writer_closed("writer queue closed before Welcome"))?;
            // The snapshot was requested and awaited above; the pair is
            // replaced wholesale by the game loop, so frame and bytes are
            // one consistent encode.
            let snapshot_frame = if let Some((frame, bytes)) = snapshot {
                tracing::info!(
                    seat = assigned_seat_u8,
                    frame,
                    bytes = bytes.len(),
                    "sending initial snapshot to peer"
                );
                sender
                    .send(NetMsg::InitialSnapshot {
                        frame,
                        engine_bytes: bytes,
                        assets_digest: assets_digest
                            .expect("opening snapshot requires the sealed assets digest"),
                    })
                    .map_err(|_| writer_closed("writer queue closed before InitialSnapshot"))?;
                Some(frame)
            } else {
                None
            };
            // Session control is durable independently of simulation ticks.
            // In particular, a scroll may open or close while this engine
            // snapshot remains frozen at the same frame.
            for message in p.modals.messages() {
                sender
                    .send(message)
                    .map_err(|_| writer_closed("writer queue closed before modal recovery"))?;
            }
            // Replay the connects published before this peer claimed its
            // seat, directed at this writer only (incumbents already have
            // them in their journals and must not receive duplicates).
            // The stamps are the originals, so the joiner's journal
            // applies them at the same target frames as everyone else's;
            // `connect_seat_replay` keeps out everything the opening
            // snapshot already reflects and everything the admission
            // following this opening will publish live.
            // `simulation_seats` reports exactly `sim_connected` for this
            // seat because the claim just installed its writer: a seat
            // the admission path will skip (and therefore never
            // republish) keeps its connect in the replay, a seat it will
            // admit gets its connect live instead.
            let joiner_sim_connected = p
                .sessions
                .simulation_seats()
                .any(|&seat| seat == assigned_seat_u8);
            for connect in
                p.connect_seat_replay(assigned_seat_u8, snapshot_frame, !joiner_sim_connected)
            {
                sender
                    .send(NetMsg::BroadcastInput {
                        server_frame: connect.server_frame,
                        origin_frame: connect.origin_frame,
                        target_frame: connect.target_frame,
                        input: connect.input,
                    })
                    .map_err(|_| writer_closed("writer queue closed before ConnectSeat replay"))?;
            }
            if let Some(transition) = p.transitions.pending() {
                sender
                    .send(NetMsg::PrepareSnapshotTransition {
                        id: transition.id,
                        payload: transition.payload.clone(),
                    })
                    .map_err(|_| writer_closed("writer queue closed before transition Prepare"))?;
            }
            // `finish_seat_connections` (through `connect_all_provisional_seats`
            // below) is the only authority for seats it admits. A seat already
            // `sim_connected` is skipped by `admit_provisional_sessions`, so only
            // the opening path can send its cached begin. Gate on that actual
            // condition, not on the claim kind: an evicted owner reclaims as an
            // `ActiveReplacement` with `sim_connected == false` and would get a
            // second begin from that authority (D26). The claim just installed
            // a writer, so `simulation_seats` reports exactly `sim_connected`
            // for this seat — whether the admission path will skip it.
            if joiner_sim_connected
                && p.transitions.pending().is_none()
                && let Some((frame, start_epoch_ms)) = p.readiness.begun
            {
                let begin_frame =
                    snapshot_frame.map_or(frame, |snapshot_frame| snapshot_frame.max(frame));
                let begin_start_epoch_ms = if begin_frame != frame {
                    try_current_epoch_ms()?.checked_add(100).ok_or_else(|| {
                        MultiplayerError::LocalState(
                            "multiplayer replacement timestamp exceeds the u64 Unix range".into(),
                        )
                    })?
                } else {
                    start_epoch_ms
                };
                sender
                    .send(NetMsg::BeginSim {
                        frame: begin_frame,
                        start_epoch_ms: begin_start_epoch_ms,
                    })
                    .map_err(|_| writer_closed("writer queue closed before cached BeginSim"))?;
            }
        }
        Ok(())
    })();
    if let Err(error) = opening_result {
        let mut p = context.peers.lock();
        p.sessions.release_seat_if_owner_at(
            assigned_seat_u8,
            owner,
            session_generation,
            i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX),
        );
        return Err(error);
    }

    // The stream is gameplay-compatible after Welcome: connect the new seat
    // into the deterministic simulation right away.
    connect_all_provisional_seats(context);
    Ok((seat_claim, write_rx))
}

pub(super) fn release_peer_session(
    context: &ServerContext,
    assigned_seat: PlayerId,
    owner: PeerOwner,
    session_generation: u64,
) {
    let _authority = context.session_dispatch.lock();
    let assigned_seat_u8 = assigned_seat.0;
    // On disconnect, park the authenticated owner identity so a future
    // reconnect reclaims the same deterministic seat. Nicknames are labels.
    // The park time starts the decision D-b TTL for this reservation.
    let release = {
        let mut p = context.peers.lock();
        let release = p.sessions.release_seat_if_owner_at(
            assigned_seat_u8,
            owner,
            session_generation,
            i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX),
        );
        if release.is_some() {
            retain_transition_peer_for_reconnect(&mut p, assigned_seat_u8);
        }
        release
    };
    // An obsolete reader's teardown must not affect a successor.
    let Some(was_sim_connected) = release else {
        return;
    };
    // The seat left this session's simulation: no shared page may await it.
    publish_session_seats(context);
    if was_sim_connected && !context.cancellation.load(Ordering::Acquire) {
        let now = context.frame_cursor.load(Ordering::Relaxed);
        let target = now.saturating_add(INPUT_DELAY_FRAMES);
        let inp = PlayerInput::new(
            PlayerId::HOST,
            PlayerCommand::DisconnectSeat {
                player_id: assigned_seat,
            },
        );
        broadcast_input(context, now, now, target, inp);
    }
}

/// Fresh unpredictable nonce for one content offer. Ambient OS randomness is
/// correct here (transport admission only, never simulation input), matching
/// the matchmaking nonce precedent; inventoried in the RNG inventory test.
#[allow(clippy::disallowed_methods)]
fn fresh_content_possession_nonce() -> [u8; 16] {
    loop {
        let nonce: [u8; 16] = rand::random();
        if nonce != [0; 16] {
            return nonce;
        }
    }
}

pub(super) async fn admit_distributed_mod(
    send: &mut SendStream,
    recv: &mut RecvStream,
    content: &HostedModContent,
    host_endpoint_id: String,
    decision_timeout: Duration,
) -> Result<bool, MultiplayerError> {
    let mut offer = content.offer(host_endpoint_id)?;
    // Single-use per offer: this nonce lives only for this admission call;
    // the client's proof must answer it over the canonical bytes.
    offer.possession_nonce = fresh_content_possession_nonce();
    write_frame_with_timeout(
        send,
        &NetMsg::ContentOffer {
            offer: offer.clone(),
        },
        CONTENT_TRANSFER_IDLE_TIMEOUT,
        "content offer",
    )
    .await?;
    let resume_offset = match read_frame_bounded_with_timeout(
        recv,
        InboundFramePolicy::ClientToServer,
        decision_timeout,
        "content decision",
    )
    .await?
    {
        Some(NetMsg::ContentRequest(robin_engine::multiplayer::ContentRequest {
            full_mod_sha256,
            resume_offset,
        })) if full_mod_sha256 == offer.full_mod_sha256 => resume_offset,
        Some(NetMsg::ContentRequest(robin_engine::multiplayer::ContentRequest {
            full_mod_sha256,
            ..
        })) => {
            return Err(MultiplayerError::ContentMismatch(
                format!(
                    "client requested distributed mod {}, offered {}",
                    robin_engine::spellforge::hex_hash(&full_mod_sha256),
                    robin_engine::spellforge::hex_hash(&offer.full_mod_sha256)
                )
                .into(),
            ));
        }
        Some(NetMsg::ContentReject(robin_engine::multiplayer::ContentReject {
            full_mod_sha256,
            reason,
        })) if full_mod_sha256 == offer.full_mod_sha256 => {
            return Err(MultiplayerError::ContentDeclined(
                format!("client declined exact host content: {reason}").into(),
            ));
        }
        Some(other) => {
            return Err(MultiplayerError::RemoteProtocol(
                format!("expected ContentRequest, got {other:?}").into(),
            ));
        }
        None => {
            return Err(MultiplayerError::Handshake(
                "connection closed before content decision".into(),
            ));
        }
    };
    if resume_offset > content.encoded.len() as u64 {
        return Err(MultiplayerError::ContentMismatch(
            format!(
                "client resume offset {resume_offset} exceeds content length {}",
                content.encoded.len()
            )
            .into(),
        ));
    }
    let mut offset = resume_offset as usize;
    let transfer_deadline = tokio::time::Instant::now() + CONTENT_TRANSFER_TIMEOUT;
    while offset < content.encoded.len() {
        let end = (offset + robin_engine::multiplayer::DISTRIBUTED_MOD_CHUNK_LIMIT)
            .min(content.encoded.len());
        let message = NetMsg::ContentChunk(robin_engine::multiplayer::ContentChunk {
            full_mod_sha256: offer.full_mod_sha256,
            offset: offset as u64,
            total_bytes: content.encoded.len() as u64,
            bytes: content.encoded[offset..end].to_vec(),
        });
        tokio::select! {
            result = write_frame_with_timeout(
                send,
                &message,
                CONTENT_TRANSFER_IDLE_TIMEOUT,
                "content chunk",
            ) => result?,
            _ = tokio::time::sleep_until(transfer_deadline) => {
                return Err(MultiplayerError::DeadlineExceeded {
                    phase: "content transfer".into(),
                    limit: CONTENT_TRANSFER_TIMEOUT,
                });
            }
        }
        offset = end;
    }
    let (joining, possession_proof) = match read_frame_bounded_with_timeout(
        recv,
        InboundFramePolicy::ClientToServer,
        CONTENT_READINESS_TIMEOUT,
        "content readiness",
    )
    .await?
    {
        Some(NetMsg::ContentReady {
            full_mod_sha256,
            possession_proof,
        }) if full_mod_sha256 == offer.full_mod_sha256 => Ok((true, possession_proof)),
        Some(NetMsg::ContentPrepared {
            full_mod_sha256,
            possession_proof,
        }) if full_mod_sha256 == offer.full_mod_sha256 => Ok((false, possession_proof)),
        Some(NetMsg::ContentReject(robin_engine::multiplayer::ContentReject {
            full_mod_sha256,
            reason,
        })) if full_mod_sha256 == offer.full_mod_sha256 => Err(MultiplayerError::ContentDeclined(
            format!("client rejected downloaded host content: {reason}").into(),
        )),
        Some(other) => Err(MultiplayerError::RemoteProtocol(
            format!("expected ContentReady/ContentPrepared, got {other:?}").into(),
        )),
        None => Err(MultiplayerError::Handshake(
            "connection closed before content readiness".into(),
        )),
    }?;
    // Possession proof, both trust crossings: a seating ContentReady, and a
    // ContentPrepared that writes the client's cache. The proof must answer
    // this offer's fresh nonce over the canonical bytes, so claiming
    // `resume_offset == len` (or any prefix) without holding the package
    // cannot seat a peer. One SHA-256 pass over at most the 130 MiB package
    // per admission, negligible next to the transfer it gates.
    if !robin_engine::multiplayer::verify_content_possession(
        &offer.possession_nonce,
        &content.encoded,
        &possession_proof,
    ) {
        let reason = "distributed-mod possession proof mismatch: client did not prove \
                      possession of the exact canonical package bytes";
        reject_opening(send, reason).await;
        return Err(MultiplayerError::ContentMismatch(reason.into()));
    }
    Ok(joining)
}

pub(super) async fn reject_opening(send: &mut SendStream, reason: &str) {
    let reason = robin_engine::multiplayer::bounded_safe_diagnostic(
        reason,
        robin_engine::multiplayer::MAX_REJECT_REASON_BYTES,
    );
    if let Err(error) = write_frame(send, &NetMsg::Reject { reason }).await {
        tracing::debug!(%error, "failed to send multiplayer opening rejection");
    }
}

/// Typed rejection for a fresh seat on an invite-required host (decision
/// D-a). `handle_incoming_peer` sends it to the peer as `NetMsg::Reject`.
pub(super) fn invite_required_rejection() -> MultiplayerError {
    MultiplayerError::Invitation(
        "this host requires a multiplayer invitation for new seats; \
         join with a browser join link or --join <ticket>"
            .into(),
    )
}

pub(super) fn authenticate_peer(
    context: &ServerContext,
    remote_id: EndpointId,
    browser_auth: Option<&BrowserPeerAuth>,
) -> Result<PeerOwner, MultiplayerError> {
    let native_owner = PeerOwner::Native(*remote_id.as_bytes());
    let Some(auth) = browser_auth else {
        if context.invite_required {
            // Expire first so a reservation past its TTL cannot masquerade
            // as a known owner (decision D-b); the watchdog sweep is the
            // background path, this keeps the admission decision exact.
            let known_owner = {
                let mut peers = context.peers.lock();
                peers
                    .sessions
                    .expire_parked_seats_at(i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX));
                peers.sessions.owner_seat(native_owner).is_some()
            };
            if !known_owner {
                return Err(invite_required_rejection());
            }
        }
        return Ok(native_owner);
    };
    let ticket =
        crate::multiplayer::join_ticket::BrowserJoinTicket::decode_authenticated(&auth.join_code)?;
    let payload = ticket.payload();
    if payload.host_endpoint_id != context.host_endpoint_id.to_string()
        || ticket.session_id()? != context.session_id.0
        || payload.expected_players != context.peers.lock().sessions.expected_players()
    {
        return Err(MultiplayerError::Invitation(
            "browser invitation does not belong to this exact hosted mission session".into(),
        ));
    }
    if payload.mission_id != context.mission_id && !context.continued_session {
        return Err(MultiplayerError::Invitation(
            "browser invitation belongs to another hosted mission".into(),
        ));
    }
    // A native client presenting a ticket signs the seat proof with its
    // transport key, so its durable key *is* the QUIC-authenticated remote
    // id. Map it to the native owner it proved possession of; every other
    // presenter keeps its separate durable browser identity. The signature
    // check below binds both forms to this exact transport.
    let owner = if auth.durable_public_key == *remote_id.as_bytes() {
        native_owner
    } else {
        PeerOwner::Browser(auth.durable_public_key)
    };
    let use_kind = {
        let mut peers = context.peers.lock();
        peers
            .sessions
            .expire_parked_seats_at(i64::try_from(elapsed_ms(context)).unwrap_or(i64::MAX));
        if peers.sessions.owner_seat(owner).is_some() {
            crate::multiplayer::join_ticket::InvitationUse::RedeemedReconnect
        } else {
            crate::multiplayer::join_ticket::InvitationUse::Initial
        }
    };
    ticket.validate_use_at(try_current_epoch_ms()? / 1000, use_kind)?;
    let public_key = iroh::PublicKey::from_bytes(&auth.durable_public_key).map_err(|error| {
        MultiplayerError::invalid_address("invalid durable browser public key", error)
    })?;
    let signature_bytes: [u8; iroh::Signature::LENGTH] =
        auth.signature.as_slice().try_into().map_err(|_| {
            MultiplayerError::Identity("browser seat proof signature must be 64 bytes".into())
        })?;
    let signature = iroh::Signature::from_bytes(&signature_bytes);
    let message = browser_seat_proof_message(
        context.session_id.0,
        *context.host_endpoint_id.as_bytes(),
        *remote_id.as_bytes(),
    );
    public_key.verify(&message, &signature).map_err(|_| {
        MultiplayerError::Identity(
            "browser seat proof does not bind this session and transport".into(),
        )
    })?;
    Ok(owner)
}

/// Keep the writer future pinned when the reader loses authority. Dropping and
/// restarting write_frame could duplicate a partially written frame header.
pub(super) async fn drive_server_peer_io(
    reader: impl std::future::Future<Output = Result<PeerReaderExit, MultiplayerError>>,
    writer: impl std::future::Future<Output = Result<(), MultiplayerError>>,
    drain_timeout: Duration,
) -> Result<(), MultiplayerError> {
    tokio::pin!(writer);
    tokio::select! {
        result = reader => match result? {
            PeerReaderExit::Closed => Ok(()),
            PeerReaderExit::Inactive => {
                tokio::time::timeout(drain_timeout, writer.as_mut())
                    .await
                    .map_err(|_| MultiplayerError::LocalState(
                        "inactive peer writer timed out draining terminal frames".into(),
                    ))?
                    .map_err(|error| error.context("peer writer"))
            }
        },
        result = writer.as_mut() => result.map_err(|error| error.context("peer writer")),
    }
}

pub(super) async fn run_server_peer_reader(
    context: &ServerContext,
    seat: PlayerId,
    session_generation: u64,
    recv: &mut RecvStream,
) -> Result<PeerReaderExit, MultiplayerError> {
    loop {
        let message = match read_frame(recv, InboundFramePolicy::ClientToServer).await {
            Ok(Some(message)) => message,
            ended => {
                // A half-close/read error must not cancel a terminal write
                // already queued by the host while this read was suspended.
                let _authority = context.session_dispatch.lock();
                if let Some(exit) = peer_reader_dispatch_result(
                    context
                        .peers
                        .lock()
                        .sessions
                        .authorize_session(seat, session_generation),
                )? {
                    return Ok(exit);
                }
                return ended.map(|_| PeerReaderExit::Closed);
            }
        };
        if let Some(exit) = peer_reader_dispatch_result(dispatch_server_peer_message(
            context,
            seat,
            session_generation,
            message,
        ))? {
            return Ok(exit);
        }
    }
}

/// Execute one decoded peer event without yielding. The authority gate remains
/// held through validation, state transitions, and local/writer queue effects;
/// a superseding claim cannot slip between a generation check and its effect.
pub(super) fn dispatch_server_peer_message(
    context: &ServerContext,
    seat: PlayerId,
    session_generation: u64,
    message: NetMsg,
) -> Result<(), PeerDispatchFailure> {
    let _authority = context.session_dispatch.lock();
    context
        .peers
        .lock()
        .sessions
        .authorize_session(seat, session_generation)?;
    apply_authenticated_peer_message(context, seat, session_generation, message)
        .map_err(PeerDispatchFailure::Protocol)
}

/// Called only while dispatch_server_peer_message retains the authority gate.
pub(super) fn apply_authenticated_peer_message(
    context: &ServerContext,
    seat: PlayerId,
    session_generation: u64,
    message: NetMsg,
) -> Result<(), MultiplayerError> {
    let remote = |message: String| MultiplayerError::RemoteProtocol(message.into());
    let closed = |message: &'static str| MultiplayerError::ChannelClosed(message.into());
    validate_server_gameplay_wire_msg(&message)?;
    match message {
        NetMsg::Latency {
            to, nonce, reply, ..
        } => super::server_dispatch::route_latency(context, seat, to, nonce, reply)?,
        NetMsg::ChatSend { text } => {
            let nickname = context.peers.lock().sessions.nickname(seat).to_owned();
            super::server_dispatch::broadcast_chat(context, nickname, text)?;
        }
        NetMsg::Cursor { state, .. } => {
            // The authenticated seat wins: a client cannot claim another seat.
            super::server_dispatch::broadcast_teammate_cursor(context, seat, state)?;
        }
        NetMsg::Input {
            origin_frame,
            command,
        } => {
            validate_peer_command_authority(seat, &command)?;
            let ready = {
                let peers = context.peers.lock();
                peers.readiness.host_frame.is_some() && peers.sessions.ready_frame(seat.0).is_some()
            };
            if !ready {
                tracing::debug!(
                    ?seat,
                    "ignoring gameplay input before host and peer snapshot readiness"
                );
                return Ok(());
            }
            let now = context.frame_cursor.load(Ordering::Relaxed);
            let target = super::server_protocol::bounded_input_target_frame(now, origin_frame);
            if target < now.max(origin_frame).saturating_add(INPUT_DELAY_FRAMES) {
                tracing::warn!(
                    ?seat,
                    now,
                    origin_frame,
                    target,
                    "multiplayer: clamped far-future peer input target to the bounded window"
                );
            }
            let inp = PlayerInput::new(seat, command);
            broadcast_input(context, now, origin_frame, target, inp);
        }
        NetMsg::Note(s) => {
            tracing::info!(?seat, note = %s, "peer note");
        }
        NetMsg::ModalProposal(proposal) => {
            if proposal.instance.session_id != context.session_id {
                return Err(remote(format!(
                    "peer {seat:?} submitted a modal proposal for another session"
                )));
            }
            context
                .incoming_tx
                .send(NetEvent::ModalProposal {
                    from: seat,
                    proposal,
                })
                .map_err(|_| closed("host modal proposal channel is closed"))?;
        }
        NetMsg::ModalDecision { .. } => {
            return Err(remote(format!(
                "peer {seat:?} attempted an authoritative modal decision"
            )));
        }
        NetMsg::CoopPauseAck(ack) => {
            // The seat comes from the authenticated session, never the frame:
            // a peer cannot acknowledge on behalf of another player.
            context
                .incoming_tx
                .send(NetEvent::CoopPauseAck { seat, ack })
                .map_err(|_| closed("host coop-pause acknowledgement channel is closed"))?;
        }
        NetMsg::ReadyToSim { frame } => {
            // An honest peer readies at the authoritative snapshot frame it
            // installed. Clamp the peer-supplied value to that snapshot
            // frame (when one is published) so no ready value can move the
            // begin frame beyond the snapshot the peer actually loaded.
            // The snapshot lock is released before the peers lock is taken.
            let snapshot_frame = context
                .initial_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(|(snapshot_frame, _)| *snapshot_frame);
            let frame = snapshot_frame.map_or(frame, |snapshot_frame| frame.min(snapshot_frame));
            let begin = {
                let mut p = context.peers.lock();
                p.sessions.record_ready(seat.0, session_generation, frame)?;
                maybe_begin_sim_locked(&mut p, elapsed_ms(context))
            };
            let begin = match begin {
                Ok(begin) => begin,
                Err(error) => {
                    fail_server(context, error.clone());
                    return Err(error);
                }
            };
            announce_begin_sim(context, begin);
            // `maybe_begin_sim_locked` either releases the barrier or evicts
            // the seats that never became ready.
            publish_session_seats(context);
        }
        NetMsg::SnapshotTransitionReady { id } => {
            if id.session_id != context.session_id {
                return Err(remote(format!(
                    "peer {seat:?} acknowledged a snapshot transition for another session"
                )));
            }
            let committed = {
                let mut peers = context.peers.lock();
                peers.transitions.acknowledge(seat, id)?;
                take_committed_snapshot_transition(&mut peers)
            };
            commit_snapshot_transition(context, committed);
        }
        NetMsg::PrepareSnapshotTransition { .. } | NetMsg::CommitSnapshotTransition { .. } => {
            return Err(remote(format!(
                "peer {seat:?} attempted a host-only snapshot transition message"
            )));
        }
        _ => unreachable!("server gameplay message was validated before dispatch"),
    }
    Ok(())
}

pub(super) fn validate_server_gameplay_wire_msg(message: &NetMsg) -> Result<(), MultiplayerError> {
    match message {
        NetMsg::Latency { .. }
        | NetMsg::ChatSend { .. }
        | NetMsg::Cursor { .. }
        | NetMsg::Input { .. }
        | NetMsg::Note(_)
        | NetMsg::ModalProposal { .. }
        | NetMsg::CoopPauseAck { .. }
        | NetMsg::ReadyToSim { .. }
        | NetMsg::SnapshotTransitionReady { .. } => Ok(()),
        NetMsg::ContentRequest { .. }
        | NetMsg::ContentReject { .. }
        | NetMsg::ContentReady { .. }
        | NetMsg::ContentPrepared { .. } => Err(MultiplayerError::RemoteProtocol(
            "content-admission message arrived in an ordinary peer session".into(),
        )),
        other => Err(MultiplayerError::RemoteProtocol(
            format!("client sent invalid server-session message {other:?}").into(),
        )),
    }
}

pub(super) fn validate_peer_command_authority(
    seat: PlayerId,
    command: &robin_engine::player_command::PlayerCommand,
) -> Result<(), MultiplayerError> {
    if command.requires_host_authority() {
        return Err(MultiplayerError::RemoteProtocol(
            format!("peer {seat:?} attempted host-authoritative command {command:?}").into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
