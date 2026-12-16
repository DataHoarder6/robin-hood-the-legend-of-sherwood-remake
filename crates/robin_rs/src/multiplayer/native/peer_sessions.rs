//! Authenticated seat ownership, independent of transport.
//!
//! A writer may detach while its generation still owns the seat. Only a
//! matching owner/generation may release that seat into a reconnect reservation.
use super::{
    HostSessionContinuation, InactivePeerSession, MultiplayerError, NetMsg, PeerDispatchFailure,
    PeerOwner, PlayerId, SeatClaim, SeatClaimKind,
};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc::UnboundedSender;

use super::server_protocol::PARKED_SEAT_BUDGET_MS;

/// One disconnected seat kept for its authenticated owner to reclaim within
/// [`PARKED_SEAT_BUDGET_MS`] of the disconnect (decision D-b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ParkedSeat {
    seat: u8,
    /// Monotonic milliseconds (host `started` clock, see `elapsed_ms` in the
    /// server module) at which the seat was parked. Signed so a reservation
    /// carried across a mission continuation can be translated to before the
    /// replacement transport's clock zero while keeping its original age.
    parked_at_ms: i64,
}

/// Runtime authority cannot be restored from diagnostic serialization.
#[derive(serde::Serialize)]
pub(super) struct PeerSessions {
    next_seat: u8,
    seats: HashMap<u8, ServerSeat>,
    #[serde(serialize_with = "serialize_reservations")]
    disconnected_seats: HashMap<PeerOwner, ParkedSeat>,
    next_session_generation: u64,
    expected_players: u32,
}

fn serialize_reservations<S: serde::Serializer>(
    reservations: &HashMap<PeerOwner, ParkedSeat>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // JSON cannot use the tagged authenticated-owner identity as an object key.
    serde::Serialize::serialize(&reservations.iter().collect::<Vec<_>>(), serializer)
}

robin_util::deny_deserialize!(
    PeerSessions,
    "peer session authority must be constructed by the live server"
);

/// One authenticated stream generation's metadata. Writer detachment is a
/// separate transition from release: snapshot commits must retain ownership
/// until continuation publication and stale reader teardown have completed.
#[derive(serde::Serialize, serde::Deserialize)]
struct ServerSeat {
    #[serde(skip)]
    sender: Option<UnboundedSender<NetMsg>>,
    nickname: String,
    owner: PeerOwner,
    claim_kind: SeatClaimKind,
    generation: u64,
    ready_frame: Option<u32>,
    sim_connected: bool,
}

impl PeerSessions {
    pub(super) fn nickname(&self, seat: PlayerId) -> &str {
        &self
            .seats
            .get(&seat.0)
            .expect("authenticated seat must exist")
            .nickname
    }
    pub(super) fn authorize_session(
        &self,
        seat: PlayerId,
        generation: u64,
    ) -> Result<(), PeerDispatchFailure> {
        let inactive = |kind| PeerDispatchFailure::Inactive {
            seat,
            generation,
            kind,
        };
        let session = self
            .seats
            .get(&seat.0)
            .ok_or_else(|| inactive(InactivePeerSession::Released))?;
        if session.generation != generation {
            return Err(inactive(InactivePeerSession::Superseded {
                current_generation: session.generation,
            }));
        }
        if session.sender.is_none() {
            return Err(inactive(InactivePeerSession::Detached));
        }
        Ok(())
    }

    pub(super) fn sender(&self, seat: &u8) -> Option<&UnboundedSender<NetMsg>> {
        self.seats.get(seat)?.sender.as_ref()
    }

    pub(super) fn senders(&self) -> impl Iterator<Item = (&u8, &UnboundedSender<NetMsg>)> {
        self.seats
            .iter()
            .filter_map(|(seat, session)| session.sender.as_ref().map(|sender| (seat, sender)))
    }

    /// Host-directed reconnect invalidates new reader effects while returning
    /// the old FIFO writer for draining. Ownership and readiness remain until
    /// generation-matched release or replacement.
    pub(super) fn detach_writer(&mut self, seat: &u8) -> Option<UnboundedSender<NetMsg>> {
        self.seats.get_mut(seat)?.sender.take()
    }

    /// Snapshot commit detaches every writer without dropping authenticated
    /// ownership needed to publish the replacement mission's continuation.
    pub(super) fn detach_all_writers(&mut self) -> Vec<UnboundedSender<NetMsg>> {
        self.seats
            .values_mut()
            .filter_map(|session| session.sender.take())
            .collect()
    }

    /// Snapshot commit detaches every writer together with its seat so the
    /// host can track commit-frame delivery per participant.
    pub(super) fn detach_all_writers_with_seats(&mut self) -> Vec<(u8, UnboundedSender<NetMsg>)> {
        self.seats
            .iter_mut()
            .filter_map(|(seat, session)| session.sender.take().map(|sender| (*seat, sender)))
            .collect()
    }

    #[cfg(test)]
    pub(super) fn sim_connected_seats(&self) -> impl Iterator<Item = &u8> {
        self.seats
            .iter()
            .filter_map(|(seat, session)| session.sim_connected.then_some(seat))
    }

    /// Seats that can take part in the mission right now: admitted, and
    /// attached to a writer that can still deliver to them. A detached writer
    /// is a reconnect in progress, so that seat is not one until it returns.
    pub(super) fn simulation_seats(&self) -> impl Iterator<Item = &u8> {
        self.seats.iter().filter_map(|(seat, session)| {
            (session.sim_connected && session.sender.is_some()).then_some(seat)
        })
    }

    #[cfg(test)]
    pub(super) fn is_sim_connected(&self, seat: &u8) -> bool {
        self.seats
            .get(seat)
            .is_some_and(|session| session.sim_connected)
    }

    /// A completed admission belongs to one stream generation, never merely
    /// to a seat number that a replacement stream could have reclaimed.
    #[cfg(test)]
    pub(super) fn admit_session(
        &mut self,
        seat: u8,
        generation: u64,
    ) -> Result<bool, PeerDispatchFailure> {
        self.authorize_session(PlayerId(seat), generation)?;
        let session = self
            .seats
            .get_mut(&seat)
            .expect("simulation connection requires an authenticated seat");
        Ok(!std::mem::replace(&mut session.sim_connected, true))
    }

    /// Admit all current provisional (freshly claimed) streams together.
    /// Detached writers are retained owners, not candidates for admission.
    pub(super) fn admit_provisional_sessions(&mut self) -> Vec<(u8, String)> {
        let mut seats = self
            .seats
            .iter_mut()
            .filter_map(|(&seat, session)| {
                if session.sender.is_none() || session.sim_connected {
                    return None;
                }
                session.sim_connected = true;
                Some((seat, session.nickname.clone()))
            })
            .collect::<Vec<_>>();
        seats.sort_unstable_by_key(|(seat, _)| *seat);
        seats
    }

    #[cfg(test)]
    pub(super) fn connect_sim_seat(&mut self, seat: u8) -> bool {
        let generation = *self.generation(&seat).expect("test seat must be claimed");
        self.admit_session(seat, generation)
            .expect("test seat must be active")
    }

    #[cfg(test)]
    pub(super) fn generation(&self, seat: &u8) -> Option<&u64> {
        self.seats.get(seat).map(|session| &session.generation)
    }

    pub(super) fn clear_ready(&mut self) {
        for session in self.seats.values_mut() {
            session.ready_frame = None;
        }
    }

    /// Seats that are admitted but cannot finish the ready barrier: their
    /// writer is gone, or they never sent a ready frame. Evicting clears
    /// admission and drops the writer; the authenticated owner stays so the
    /// client re-admits from a snapshot instead of freezing the session.
    pub(super) fn evict_unready_seats(&mut self) -> Vec<u8> {
        let mut evicted = self
            .seats
            .iter()
            .filter_map(|(&seat, session)| {
                (session.sim_connected
                    && (session.sender.is_none() || session.ready_frame.is_none()))
                .then_some(seat)
            })
            .collect::<Vec<_>>();
        evicted.sort_unstable();
        for &seat in &evicted {
            let session = self
                .seats
                .get_mut(&seat)
                .expect("evicted seat is authenticated");
            session.sim_connected = false;
            session.ready_frame = None;
            session.sender = None;
        }
        evicted
    }

    pub(super) fn record_ready(
        &mut self,
        seat: u8,
        generation: u64,
        frame: u32,
    ) -> Result<(), MultiplayerError> {
        self.authorize_session(PlayerId(seat), generation)
            .map_err(|error| MultiplayerError::PeerSession(std::sync::Arc::new(error)))?;
        let session = self
            .seats
            .get_mut(&seat)
            .expect("authorized session exists");
        session.ready_frame = Some(frame);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn owner_seats(&self) -> HashMap<PeerOwner, u8> {
        self.continuation_reservations_at(0).0
    }

    /// Seat map plus, for seats already parked, how long each has been parked
    /// at `now_ms`. Active seats carry no age: they park at the handoff
    /// instant itself. Ages (not raw clock values) cross a continuation, so
    /// they survive the replacement transport's fresh monotonic clock.
    pub(super) fn continuation_reservations_at(
        &self,
        now_ms: i64,
    ) -> (HashMap<PeerOwner, u8>, HashMap<PeerOwner, i64>) {
        let mut owners = HashMap::with_capacity(self.disconnected_seats.len() + self.seats.len());
        let mut parked_age_ms = HashMap::with_capacity(self.disconnected_seats.len());
        let mut occupied = HashSet::with_capacity(owners.capacity());
        for (&owner, parked) in &self.disconnected_seats {
            assert!(
                occupied.insert(parked.seat),
                "duplicate retained seat ownership"
            );
            assert_eq!(
                owners.insert(owner, parked.seat),
                None,
                "owner has multiple seat claims"
            );
            parked_age_ms.insert(owner, now_ms.saturating_sub(parked.parked_at_ms).max(0));
        }
        for (&seat, session) in &self.seats {
            assert!(
                occupied.insert(seat),
                "active seat is also reserved for a disconnected owner"
            );
            assert_eq!(
                owners.insert(session.owner, seat),
                None,
                "owner has multiple seat claims"
            );
        }
        (owners, parked_age_ms)
    }

    /// Expire parked reservations at or past the TTL, freeing their seat
    /// numbers for reuse. Returns the expired `(owner, seat)` pairs sorted
    /// by seat. Active seats are never expired here: a seat the ready
    /// barrier evicted keeps its authenticated owner in `seats`.
    pub(super) fn expire_parked_seats_at(&mut self, now_ms: i64) -> Vec<(PeerOwner, u8)> {
        let ttl_ms = i64::try_from(PARKED_SEAT_BUDGET_MS).unwrap_or(i64::MAX);
        let mut expired = self
            .disconnected_seats
            .iter()
            .filter_map(|(&owner, parked)| {
                (now_ms.saturating_sub(parked.parked_at_ms) >= ttl_ms)
                    .then_some((owner, parked.seat))
            })
            .collect::<Vec<_>>();
        expired.sort_unstable_by_key(|(_, seat)| *seat);
        for (owner, _) in &expired {
            self.disconnected_seats.remove(owner);
        }
        expired
    }

    /// The lowest seat number no active or parked owner holds, below the
    /// configured player count. Seat 0 is the host and is never allocated.
    fn lowest_free_seat(&self) -> Option<u8> {
        let occupied = self
            .seats
            .keys()
            .copied()
            .chain(self.disconnected_seats.values().map(|parked| parked.seat))
            .collect::<HashSet<_>>();
        (1..self.expected_players)
            .filter_map(|seat| u8::try_from(seat).ok())
            .find(|seat| !occupied.contains(seat))
    }

    pub(super) fn new(expected_players: u32) -> Self {
        Self {
            next_seat: 1,
            seats: HashMap::new(),
            disconnected_seats: HashMap::new(),
            next_session_generation: 1,
            expected_players,
        }
    }

    pub(super) fn from_continuation(continuation: &HostSessionContinuation) -> Self {
        let next_seat = continuation
            .owner_seats
            .values()
            .copied()
            .max()
            .map_or(1, |seat| {
                seat.checked_add(1).expect("multiplayer seat overflow")
            });
        Self {
            next_seat,
            seats: HashMap::new(),
            // A reservation's age at handoff becomes a negative offset from
            // this transport's clock zero, so the TTL still measures from
            // the original disconnect across the continuation (decision
            // D-b). Owners active at handoff have no recorded age and park
            // at the handoff instant.
            disconnected_seats: continuation
                .owner_seats
                .iter()
                .map(|(&owner, &seat)| {
                    let age = continuation.parked_age_ms.get(&owner).copied().unwrap_or(0);
                    (
                        owner,
                        ParkedSeat {
                            seat,
                            parked_at_ms: -age,
                        },
                    )
                })
                .collect(),
            next_session_generation: 1,
            expected_players: continuation.expected_players,
        }
    }

    pub(super) fn owner_seat(&self, owner: PeerOwner) -> Option<u8> {
        self.seats
            .iter()
            .find_map(|(&seat, session)| (session.owner == owner).then_some(seat))
            .or_else(|| {
                self.disconnected_seats
                    .get(&owner)
                    .map(|parked| parked.seat)
            })
    }

    pub(super) fn claim_seat(
        &mut self,
        owner: PeerOwner,
        nickname: &str,
        sender: UnboundedSender<NetMsg>,
    ) -> Result<SeatClaim, MultiplayerError> {
        // Prepare all fallible counters before consuming a retained reservation
        // or advancing allocation. Failed claims must leave ownership intact.
        let generation = self.next_session_generation;
        let next_generation = generation.checked_add(1).ok_or_else(|| {
            MultiplayerError::LocalState("multiplayer session generation overflow".into())
        })?;
        let (seat, kind) = if let Some(active) = self
            .seats
            .iter()
            .find_map(|(&seat, session)| (session.owner == owner).then_some(seat))
        {
            assert!(
                !self.disconnected_seats.contains_key(&owner),
                "active owner also has a disconnected reservation"
            );
            (active, SeatClaimKind::ActiveReplacement)
        } else if let Some(disconnected) = self.disconnected_seats.remove(&owner) {
            assert!(
                !self.seats.contains_key(&disconnected.seat),
                "retained seat already has an active owner"
            );
            (disconnected.seat, SeatClaimKind::Reconnect)
        } else {
            // Fresh claims reuse the lowest free seat number, so a seat
            // freed by TTL expiry (decision D-b) is handed out again instead
            // of stranding it behind the monotonic high-water mark.
            let Some(next) = self.lowest_free_seat() else {
                return Err(MultiplayerError::Handshake(
                    format!(
                        "multiplayer session already has its configured {} players",
                        self.expected_players
                    )
                    .into(),
                ));
            };
            self.next_seat =
                self.next_seat.max(next.checked_add(1).ok_or_else(|| {
                    MultiplayerError::LocalState("multiplayer seat overflow".into())
                })?);
            (next, SeatClaimKind::Fresh)
        };
        self.next_session_generation = next_generation;
        let sim_connected = self
            .seats
            .get(&seat)
            .is_some_and(|session| session.sim_connected);
        self.seats.insert(
            seat,
            ServerSeat {
                sender: Some(sender),
                nickname: nickname.to_owned(),
                owner,
                claim_kind: kind,
                generation,
                ready_frame: None,
                sim_connected,
            },
        );
        Ok(SeatClaim {
            seat,
            generation,
            kind,
        })
    }

    /// Park a released seat at `now_ms` (host monotonic clock). The seat
    /// stays reserved for this owner until [`Self::expire_parked_seats_at`]
    /// sweeps it at the TTL (decision D-b).
    pub(super) fn release_seat_if_owner_at(
        &mut self,
        seat: u8,
        owner: PeerOwner,
        generation: u64,
        now_ms: i64,
    ) -> Option<bool> {
        let session = self.seats.get(&seat)?;
        if session.generation != generation || session.owner != owner {
            return None;
        }
        let session = self
            .seats
            .remove(&seat)
            .expect("matched active seat exists");
        assert_eq!(
            self.disconnected_seats.insert(
                owner,
                ParkedSeat {
                    seat,
                    parked_at_ms: now_ms,
                }
            ),
            None
        );
        Some(session.sim_connected)
    }

    /// Test compatibility wrapper parking at the clock origin. Production
    /// releases must use [`Self::release_seat_if_owner_at`] with the host
    /// monotonic clock so the TTL measures the real disconnect.
    #[cfg(test)]
    pub(super) fn release_seat_if_owner(
        &mut self,
        seat: u8,
        owner: PeerOwner,
        generation: u64,
    ) -> Option<bool> {
        self.release_seat_if_owner_at(seat, owner, generation, 0)
    }

    pub(super) fn expected_players(&self) -> u32 {
        self.expected_players
    }

    /// Readiness projection contains no writable session authority.
    pub(super) fn readiness(&self) -> impl Iterator<Item = (bool, bool, Option<u32>)> + '_ {
        self.seats.values().map(|session| {
            (
                session.sim_connected,
                session.sender.is_some(),
                session.ready_frame,
            )
        })
    }

    pub(super) fn ready_frame(&self, seat: u8) -> Option<u32> {
        self.seats
            .get(&seat)
            .expect("readiness requires an authenticated seat")
            .ready_frame
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ServerPeers, maybe_begin_sim_locked};
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;
    fn claim_test_seat(peers: &mut ServerPeers, seat: u8, sender: UnboundedSender<NetMsg>) {
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([seat; 32]), "test peer", sender)
            .unwrap();
        assert_eq!(claim.seat, seat);
    }

    #[test]
    fn stale_admission_and_readiness_cannot_mutate_a_replacement_session() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let first = sessions.claim_seat(owner, "first", sender).unwrap();
        sessions
            .record_ready(first.seat, first.generation, 10)
            .unwrap();
        let (sender, _replacement_receiver) = unbounded_channel();
        let replacement = sessions.claim_seat(owner, "replacement", sender).unwrap();

        assert!(matches!(
            sessions.admit_session(first.seat, first.generation),
            Err(PeerDispatchFailure::Inactive {
                kind: InactivePeerSession::Superseded { .. },
                ..
            })
        ));
        assert!(
            sessions
                .record_ready(first.seat, first.generation, 20)
                .is_err()
        );
        assert_eq!(
            sessions.release_seat_if_owner(first.seat, owner, first.generation),
            None
        );
        assert!(!sessions.is_sim_connected(&replacement.seat));
        assert_eq!(sessions.ready_frame(replacement.seat), None);
        assert!(sessions.sender(&replacement.seat).is_some());

        assert!(
            sessions
                .admit_session(replacement.seat, replacement.generation)
                .unwrap()
        );
        sessions
            .record_ready(replacement.seat, replacement.generation, 30)
            .unwrap();
        assert_eq!(sessions.ready_frame(replacement.seat), Some(30));
        let _draining_writer = sessions.detach_writer(&replacement.seat).unwrap();
        assert!(matches!(
            sessions.admit_session(replacement.seat, replacement.generation),
            Err(PeerDispatchFailure::Inactive {
                kind: InactivePeerSession::Detached,
                ..
            })
        ));
        assert!(
            sessions
                .record_ready(replacement.seat, replacement.generation, 40)
                .is_err()
        );
        assert_eq!(sessions.ready_frame(replacement.seat), Some(30));
        assert_eq!(sessions.owner_seat(owner), Some(replacement.seat));
    }

    #[test]
    fn provisional_admission_excludes_detached_writers_and_is_idempotent() {
        let mut sessions = PeerSessions::new(4);
        let mut claims = Vec::new();
        let mut receivers = Vec::new();
        for byte in 1..=3 {
            let (sender, receiver) = unbounded_channel();
            receivers.push(receiver);
            claims.push(
                sessions
                    .claim_seat(
                        PeerOwner::Native([byte; 32]),
                        &format!("peer {byte}"),
                        sender,
                    )
                    .unwrap(),
            );
        }
        let _draining_writer = sessions.detach_writer(&claims[1].seat).unwrap();
        assert_eq!(
            sessions.admit_provisional_sessions(),
            vec![(1, "peer 1".into()), (3, "peer 3".into())]
        );
        assert!(sessions.admit_provisional_sessions().is_empty());
        assert!(!sessions.is_sim_connected(&2));
        assert_eq!(sessions.owner_seats().len(), 3);
    }

    #[test]
    fn session_diagnostics_cannot_restore_live_or_reserved_authority() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Browser([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let claim = sessions.claim_seat(owner, "peer", sender).unwrap();
        for release in [false, true] {
            if release {
                assert_eq!(
                    sessions.release_seat_if_owner(claim.seat, owner, claim.generation),
                    Some(false)
                );
            }
            let encoded = serde_json::to_string(&sessions).unwrap();
            let error = serde_json::from_str::<PeerSessions>(&encoded)
                .err()
                .expect("diagnostics cannot restore runtime authority");
            assert!(
                error
                    .to_string()
                    .contains("must be constructed by the live server")
            );
        }
    }
    #[test]
    fn ready_barrier_eviction_drops_admission_and_writer_but_keeps_the_owner() {
        use super::super::server_protocol::ReadyDecision;
        let mut peers = ServerPeers::new(3);
        for seat in [1, 2] {
            let (sender, _receiver) = unbounded_channel();
            claim_test_seat(&mut peers, seat, sender);
            peers.sessions.connect_sim_seat(seat);
        }
        let generation = *peers.sessions.generation(&1).unwrap();
        peers.sessions.record_ready(1, generation, 20).unwrap();
        peers.readiness.host_frame = Some(10);
        assert_eq!(
            peers.readiness.candidate(0, 2, peers.sessions.readiness()),
            ReadyDecision::Wait
        );
        assert_eq!(peers.sessions.evict_unready_seats(), vec![2]);
        assert!(!peers.sessions.is_sim_connected(&2));
        assert!(peers.sessions.sender(&2).is_none());
        assert_eq!(
            peers
                .sessions
                .owner_seats()
                .get(&PeerOwner::Native([2; 32])),
            Some(&2),
            "the evicted seat keeps its owner so it can re-admit"
        );
        assert_eq!(
            peers.readiness.forced_frame(peers.sessions.readiness()),
            Some(20),
            "the forced release keeps the frame the ready peer reported"
        );
        assert_eq!(
            peers.sessions.senders().count(),
            1,
            "only the ready peer keeps a writer to receive BeginSim"
        );
    }

    #[test]
    fn peer_ready_to_sim_u32_max_cannot_poison_begin_frame() {
        // Host/snapshot frame is 10. A non-sim-connected seat reporting
        // ReadyToSim{u32::MAX} must not move the begin frame past it; only
        // the admitted peer's honest snapshot-frame ready counts.
        let mut peers = ServerPeers::new(3);
        for seat in [1, 2] {
            let (sender, _receiver) = unbounded_channel();
            claim_test_seat(&mut peers, seat, sender);
        }
        peers.sessions.connect_sim_seat(1);
        let generation1 = *peers.sessions.generation(&1).unwrap();
        let generation2 = *peers.sessions.generation(&2).unwrap();
        peers.sessions.record_ready(1, generation1, 10).unwrap();
        peers
            .sessions
            .record_ready(2, generation2, u32::MAX)
            .unwrap();
        peers.readiness.host_frame = Some(10);
        // The recorded MAX sits on a non-sim-connected seat. Neither the
        // quorum candidate nor the forced (expiry) release may let it move
        // the begin frame past the host/snapshot frame 10.
        use super::super::server_protocol::ReadyDecision;
        let facts = [(true, true, Some(10)), (false, true, Some(u32::MAX))];
        assert_eq!(
            peers.readiness.candidate(0, 2, facts),
            ReadyDecision::Begin(10)
        );
        let forced = peers
            .readiness
            .forced_frame([(true, true, Some(10)), (false, true, Some(u32::MAX))]);
        assert!(
            forced.is_some_and(|frame| frame <= 10),
            "non-sim ReadyToSim(u32::MAX) poisoned the forced begin frame to {forced:?}"
        );
        assert_eq!(forced, Some(10));
    }

    #[test]
    fn registry_detachment_and_replacement_preserve_ownership_but_reset_readiness() {
        let mut peers = ServerPeers::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let first = peers.sessions.claim_seat(owner, "first", sender).unwrap();
        peers.sessions.connect_sim_seat(first.seat);
        peers
            .sessions
            .seats
            .get_mut(&first.seat)
            .unwrap()
            .ready_frame = Some(20);
        peers.readiness.host_frame = Some(10);
        let detached = peers.sessions.detach_writer(&first.seat).unwrap();
        assert_eq!(peers.sessions.owner_seats().get(&owner), Some(&first.seat));
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());

        let (sender, _replacement_receiver) = unbounded_channel();
        let replacement = peers
            .sessions
            .claim_seat(owner, "replacement", sender)
            .unwrap();
        let session = &peers.sessions.seats[&first.seat];
        assert_eq!(session.claim_kind, SeatClaimKind::ActiveReplacement);
        assert_eq!(session.nickname, "replacement");
        assert!(session.sim_connected);
        assert_eq!(session.ready_frame, None);
        drop(detached);
        assert_eq!(
            peers
                .sessions
                .release_seat_if_owner(first.seat, owner, first.generation),
            None
        );
        assert_eq!(
            peers.sessions.release_seat_if_owner(
                first.seat,
                PeerOwner::Native([9; 32]),
                replacement.generation
            ),
            None
        );
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());
        peers
            .sessions
            .seats
            .get_mut(&first.seat)
            .unwrap()
            .ready_frame = Some(30);
        let (frame, _, senders) = maybe_begin_sim_locked(&mut peers, 0).unwrap().unwrap();
        assert_eq!(frame, 30);
        assert_eq!(senders.len(), 1);
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());

        assert_eq!(
            peers
                .sessions
                .release_seat_if_owner(first.seat, owner, replacement.generation),
            Some(true)
        );
        assert!(peers.sessions.seats.is_empty());
        assert_eq!(peers.sessions.owner_seats().get(&owner), Some(&first.seat));
        let (sender, _reconnect_receiver) = unbounded_channel();
        let reconnect = peers
            .sessions
            .claim_seat(owner, "reconnect", sender)
            .unwrap();
        assert_eq!(reconnect.kind, SeatClaimKind::Reconnect);
        assert_eq!(reconnect.seat, first.seat);
        assert!(!peers.sessions.is_sim_connected(&reconnect.seat));
        assert_eq!(peers.sessions.seats[&reconnect.seat].ready_frame, None);
    }

    #[test]
    fn registry_ready_barrier_requires_admission_and_resets_all_frames() {
        let mut peers = ServerPeers::new(3);
        for seat in [1, 2] {
            let (sender, _receiver) = unbounded_channel();
            claim_test_seat(&mut peers, seat, sender);
            peers
                .sessions
                .record_ready(seat, u64::from(seat), 10 + u32::from(seat))
                .unwrap();
        }
        peers.readiness.host_frame = Some(9);
        peers.sessions.connect_sim_seat(2);
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());
        peers.sessions.connect_sim_seat(1);
        peers.sessions.clear_ready();
        assert!(
            peers
                .sessions
                .seats
                .values()
                .all(|session| session.ready_frame.is_none())
        );
        peers.sessions.record_ready(1, 1, 50).unwrap();
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());
        peers.sessions.record_ready(2, 2, 40).unwrap();
        let (frame, _, senders) = maybe_begin_sim_locked(&mut peers, 0).unwrap().unwrap();
        assert_eq!(frame, 50);
        assert_eq!(senders.len(), 2);
        assert_eq!(peers.sessions.detach_all_writers().len(), 2);
        assert_eq!(peers.sessions.owner_seats().len(), 2);
        assert_eq!(peers.sessions.sim_connected_seats().count(), 2);
    }

    #[test]
    fn registry_rejects_readiness_without_an_authenticated_session() {
        let mut peers = ServerPeers::new(2);
        assert!(
            peers
                .sessions
                .record_ready(1, 1, 10)
                .unwrap_err()
                .to_string()
                .contains("has no active authenticated session")
        );
        let (sender, _receiver) = unbounded_channel();
        claim_test_seat(&mut peers, 1, sender);
        peers.sessions.record_ready(1, 1, 20).unwrap();
        let session = &peers.sessions.seats[&1];
        let (owner, generation) = (session.owner, session.generation);
        assert_eq!(
            peers.sessions.release_seat_if_owner(1, owner, generation),
            Some(false)
        );
        assert!(
            peers
                .sessions
                .record_ready(1, 1, 30)
                .unwrap_err()
                .to_string()
                .contains("has no active authenticated session")
        );
        assert!(peers.sessions.seats.is_empty());
        assert_eq!(peers.sessions.owner_seat(owner), Some(1));
    }

    #[test]
    fn registry_generation_overflow_does_not_consume_any_claim() {
        for release in [false, true] {
            let mut peers = ServerPeers::new(3);
            let owner = PeerOwner::Native([7; 32]);
            let (sender, _receiver) = unbounded_channel();
            let first = peers.sessions.claim_seat(owner, "first", sender).unwrap();
            if release {
                assert_eq!(
                    peers
                        .sessions
                        .release_seat_if_owner(first.seat, owner, first.generation),
                    Some(false)
                );
            }
            let owners = peers.sessions.owner_seats();
            let next_seat = peers.sessions.next_seat;
            peers.sessions.next_session_generation = u64::MAX;
            for candidate in [owner, PeerOwner::Native([8; 32])] {
                let (sender, _receiver) = unbounded_channel();
                assert!(
                    peers
                        .sessions
                        .claim_seat(candidate, "failed", sender)
                        .unwrap_err()
                        .to_string()
                        .contains("generation overflow")
                );
                assert_eq!(peers.sessions.owner_seats(), owners);
                assert_eq!(peers.sessions.next_seat, next_seat);
                assert_eq!(peers.sessions.next_session_generation, u64::MAX);
                assert_eq!(
                    peers.sessions.generation(&first.seat).copied(),
                    (!release).then_some(first.generation)
                );
            }
        }
    }

    #[test]
    fn registry_serialization_cannot_restore_a_writer() {
        let mut peers = ServerPeers::new(2);
        let (sender, _receiver) = unbounded_channel();
        claim_test_seat(&mut peers, 1, sender);
        let encoded = serde_json::to_string(&peers.sessions.seats[&1]).unwrap();
        let decoded: ServerSeat = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.sender.is_none());
        assert_eq!(decoded.owner, peers.sessions.seats[&1].owner);
        assert_eq!(decoded.generation, peers.sessions.seats[&1].generation);
    }

    const PARKED_TTL_MS: i64 = 15 * 60 * 1_000;

    #[test]
    fn parked_seat_expires_after_ttl_and_number_is_reused() {
        let mut sessions = PeerSessions::new(3);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let claim = sessions.claim_seat(owner, "first", sender).unwrap();
        assert_eq!(claim.seat, 1);
        assert_eq!(
            sessions.release_seat_if_owner_at(claim.seat, owner, claim.generation, 10_000),
            Some(false)
        );
        // One millisecond short of the TTL the reservation still stands.
        assert!(
            sessions
                .expire_parked_seats_at(10_000 + PARKED_TTL_MS - 1)
                .is_empty()
        );
        assert_eq!(sessions.owner_seat(owner), Some(1));
        // At the TTL the reservation expires and frees seat 1.
        assert_eq!(
            sessions.expire_parked_seats_at(10_000 + PARKED_TTL_MS),
            vec![(owner, 1)]
        );
        assert_eq!(sessions.owner_seat(owner), None);
        let (sender, _receiver) = unbounded_channel();
        let reused = sessions
            .claim_seat(PeerOwner::Native([8; 32]), "second", sender)
            .unwrap();
        assert_eq!(reused.seat, 1, "the freed seat number is reused");
        assert_eq!(reused.kind, SeatClaimKind::Fresh);
    }

    #[test]
    fn parked_seat_within_ttl_reclaims_same_number() {
        let mut sessions = PeerSessions::new(3);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let claim = sessions.claim_seat(owner, "first", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner_at(claim.seat, owner, claim.generation, 5_000),
            Some(false)
        );
        // A fresh owner cannot take the parked seat within the TTL.
        let (sender, _receiver) = unbounded_channel();
        let other = sessions
            .claim_seat(PeerOwner::Native([8; 32]), "other", sender)
            .unwrap();
        assert_eq!(other.seat, 2);
        assert!(
            sessions
                .expire_parked_seats_at(5_000 + PARKED_TTL_MS - 1)
                .is_empty()
        );
        let (sender, _receiver) = unbounded_channel();
        let reclaimed = sessions.claim_seat(owner, "returned", sender).unwrap();
        assert_eq!(reclaimed.seat, 1);
        assert_eq!(reclaimed.kind, SeatClaimKind::Reconnect);
    }

    #[test]
    fn expired_owner_cannot_reclaim_after_reuse() {
        let mut sessions = PeerSessions::new(2);
        let expired_owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = unbounded_channel();
        let claim = sessions.claim_seat(expired_owner, "first", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner_at(claim.seat, expired_owner, claim.generation, 0),
            Some(false)
        );
        assert_eq!(
            sessions.expire_parked_seats_at(PARKED_TTL_MS),
            vec![(expired_owner, 1)]
        );
        let (sender, _receiver) = unbounded_channel();
        let replacement = sessions
            .claim_seat(PeerOwner::Native([8; 32]), "replacement", sender)
            .unwrap();
        assert_eq!(replacement.seat, 1);
        assert_ne!(replacement.generation, claim.generation);
        // The stale owner's generation cannot release or authorize against
        // the replacement session that reused its seat.
        assert_eq!(
            sessions.release_seat_if_owner_at(
                1,
                expired_owner,
                claim.generation,
                PARKED_TTL_MS + 1
            ),
            None
        );
        assert!(matches!(
            sessions.authorize_session(PlayerId(1), claim.generation),
            Err(PeerDispatchFailure::Inactive {
                kind: InactivePeerSession::Superseded { .. },
                ..
            })
        ));
        assert_eq!(sessions.owner_seat(expired_owner), None);
        // With the roster full again, the expired owner has no seat to take.
        let (sender, _receiver) = unbounded_channel();
        assert!(sessions.claim_seat(expired_owner, "stale", sender).is_err());
        assert_eq!(sessions.owner_seat(PeerOwner::Native([8; 32])), Some(1));
    }

    #[test]
    fn continuation_preserves_reservation_until_ttl() {
        let mut sessions = PeerSessions::new(3);
        let parked_owner = PeerOwner::Native([7; 32]);
        let active_owner = PeerOwner::Native([8; 32]);
        let (sender, _receiver) = unbounded_channel();
        let claim = sessions.claim_seat(parked_owner, "first", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner_at(claim.seat, parked_owner, claim.generation, 10_000),
            Some(false)
        );
        let (sender, _receiver) = unbounded_channel();
        let active = sessions.claim_seat(active_owner, "active", sender).unwrap();
        assert_eq!(active.seat, 2);

        // Handoff at t=25_000: the parked seat has already aged 15 s, the
        // active seat parks at the handoff instant.
        let (owner_seats, parked_age_ms) = sessions.continuation_reservations_at(25_000);
        assert_eq!(parked_age_ms.get(&parked_owner), Some(&15_000));
        assert!(!parked_age_ms.contains_key(&active_owner));
        let continuation = HostSessionContinuation {
            host_endpoint_id: iroh::SecretKey::from_bytes(&[3; 32]).public(),
            session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
            expected_players: 3,
            owner_seats,
            parked_age_ms,
            invite_required: true,
            relay_url: None,
        };
        let mut restored = PeerSessions::from_continuation(&continuation);
        assert_eq!(restored.owner_seat(parked_owner), Some(1));
        assert_eq!(restored.owner_seat(active_owner), Some(2));
        // The replacement transport's clock starts at zero; the parked
        // reservation still expires TTL after its original disconnect.
        assert!(
            restored
                .expire_parked_seats_at(PARKED_TTL_MS - 15_000 - 1)
                .is_empty()
        );
        assert_eq!(
            restored.expire_parked_seats_at(PARKED_TTL_MS - 15_000),
            vec![(parked_owner, 1)]
        );
        // The handoff-active owner's reservation survives, and the freed
        // seat number is reusable by a fresh owner.
        let (sender, _receiver) = unbounded_channel();
        let reclaimed = restored.claim_seat(active_owner, "active", sender).unwrap();
        assert_eq!(reclaimed.seat, 2);
        assert_eq!(reclaimed.kind, SeatClaimKind::Reconnect);
        let (sender, _receiver) = unbounded_channel();
        let reused = restored
            .claim_seat(PeerOwner::Native([9; 32]), "fresh", sender)
            .unwrap();
        assert_eq!(reused.seat, 1);
        assert_eq!(reused.kind, SeatClaimKind::Fresh);
    }
}
