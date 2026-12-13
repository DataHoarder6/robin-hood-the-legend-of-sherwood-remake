//! Authenticated seat ownership, independent of transport.
//!
//! A writer may detach while its generation still owns the seat. Only a
//! matching owner/generation may release that seat into a reconnect reservation.
use super::peer_limits::{PeerBudget, PeerWriter};
use super::server_protocol::ReadyFrameError;
use super::{
    HostSessionContinuation, InactivePeerSession, MultiplayerError, PeerDispatchFailure, PeerOwner,
    PlayerId, SeatClaim, SeatClaimKind,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::Sender;

/// A released seat held for its authenticated owner's next connection.
#[derive(Clone, Copy, Debug)]
pub(super) struct SeatReservation {
    seat: u8,
    expires_at: web_time::Instant,
}

/// How long a released seat stays reserved. Equal to the window in which a
/// dropped client may still be retrying, plus one whole attempt of slack for
/// detection skew; the client gives up at `RECONNECT_BUDGET`.
const SEAT_RESERVATION_TTL: std::time::Duration =
    crate::multiplayer::client_session::RECONNECT_BUDGET
        .saturating_add(crate::multiplayer::client_session::RECONNECT_ATTEMPT);

/// Runtime authority cannot be restored from diagnostic serialization.
#[derive(serde::Serialize)]
pub(super) struct PeerSessions {
    seats: HashMap<u8, ServerSeat>,
    #[serde(serialize_with = "serialize_reservations")]
    disconnected_seats: HashMap<PeerOwner, SeatReservation>,
    next_session_generation: u64,
    expected_players: u32,
}

fn serialize_reservations<S: serde::Serializer>(
    reservations: &HashMap<PeerOwner, SeatReservation>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // JSON cannot use the tagged authenticated-owner identity as an object key.
    serde::Serialize::serialize(
        &reservations
            .iter()
            .map(|(owner, reservation)| (owner, reservation.seat))
            .collect::<Vec<_>>(),
        serializer,
    )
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
    sender: Option<PeerWriter>,
    /// This generation's inbound budget. One per claimed seat, dropped with
    /// the seat, so no claim can exist without exactly one budget.
    #[serde(skip, default = "PeerBudget::full")]
    budget: PeerBudget,
    nickname: String,
    owner: PeerOwner,
    claim_kind: SeatClaimKind,
    generation: u64,
    ready_frame: Option<u32>,
    /// Newest snapshot frame queued to this seat's writer. Host-owned: the
    /// seat cannot have adopted a frame this host never sent it.
    snapshot_frame: Option<u32>,
    sim_connected: bool,
    /// Target frame and nickname of the `ConnectSeat` this generation
    /// admitted the seat with, retained across an `ActiveReplacement`
    /// reclaim. The host's own engine already applied the connect at this
    /// frame with this nickname (both are hashed engine state), so a
    /// replacement writer receives it stamped and named exactly as
    /// published — never at a fresh snapshot-relative frame, which would
    /// straddle the next hash boundary, and never under the reclaim's
    /// Hello nickname, which the host never applied. The joiner's
    /// late-input splice replays it into the adopted journal at its
    /// original slot. `None` until admission publishes the connect.
    connect_target_frame: Option<u32>,
    connect_nickname: Option<String>,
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

    pub(super) fn sender(&self, seat: &u8) -> Option<&PeerWriter> {
        self.seats.get(seat)?.sender.as_ref()
    }

    pub(super) fn senders(&self) -> impl Iterator<Item = (&u8, &PeerWriter)> {
        self.seats
            .iter()
            .filter_map(|(seat, session)| session.sender.as_ref().map(|sender| (seat, sender)))
    }

    /// Host-directed reconnect invalidates new reader effects while returning
    /// the old FIFO writer for draining. Ownership and readiness remain until
    /// generation-matched release or replacement.
    pub(super) fn detach_writer(&mut self, seat: &u8) -> Option<PeerWriter> {
        self.seats.get_mut(seat)?.sender.take()
    }

    /// Detach only the writer of `generation`: an overflow reported by a stale
    /// queue must never take a successor's writer.
    pub(super) fn detach_writer_if_generation(
        &mut self,
        seat: u8,
        generation: u64,
    ) -> Option<PeerWriter> {
        let session = self.seats.get_mut(&seat)?;
        (session.generation == generation)
            .then(|| session.sender.take())
            .flatten()
    }

    /// Snapshot commit detaches every writer without dropping authenticated
    /// ownership needed to publish the replacement mission's continuation.
    pub(super) fn detach_all_writers(&mut self) -> Vec<PeerWriter> {
        self.seats
            .values_mut()
            .filter_map(|session| session.sender.take())
            .collect()
    }

    /// Snapshot commit detaches every writer together with its seat so the
    /// host can track commit-frame delivery per participant.
    pub(super) fn detach_all_writers_with_seats(&mut self) -> Vec<(u8, PeerWriter)> {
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

    /// The `ConnectSeat` target and nickname this seat was admitted with,
    /// if any. Kept across an `ActiveReplacement` reclaim so the opening
    /// path can resend the connect exactly as the host applied it.
    pub(super) fn connect_target(&self, seat: &u8) -> Option<(u32, &str)> {
        self.seats.get(seat).and_then(|session| {
            Some((
                session.connect_target_frame?,
                session.connect_nickname.as_deref()?,
            ))
        })
    }

    /// Record the `ConnectSeat` target and nickname just published for
    /// `seat`, under the same peers lock that will broadcast it.
    pub(super) fn record_connect_target(&mut self, seat: u8, target_frame: u32, nickname: &str) {
        let session = self
            .seats
            .get_mut(&seat)
            .expect("a published connect requires an authenticated seat");
        session.connect_target_frame = Some(target_frame);
        session.connect_nickname = Some(nickname.to_owned());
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

    /// Record the snapshot frame just queued to `seat`'s writer, under the same
    /// peers lock that queued it.
    pub(super) fn record_snapshot_sent(&mut self, seat: u8, frame: u32) {
        self.seats
            .get_mut(&seat)
            .expect("a claimed seat receives its snapshot")
            .snapshot_frame = Some(frame);
    }

    /// Record a snapshot broadcast: every seat with a live writer was sent it.
    pub(super) fn record_snapshot_broadcast(&mut self, frame: u32) {
        for session in self.seats.values_mut() {
            if session.sender.is_some() {
                session.snapshot_frame = Some(frame);
            }
        }
    }

    pub(super) fn record_ready(
        &mut self,
        seat: u8,
        generation: u64,
        announced: u32,
        ceiling: Option<u32>,
    ) -> Result<(), MultiplayerError> {
        // Generation first: a superseded stream learns nothing about the session.
        self.authorize_session(PlayerId(seat), generation)
            .map_err(|error| MultiplayerError::PeerSession(std::sync::Arc::new(error)))?;
        let remote =
            |error: ReadyFrameError| MultiplayerError::RemoteProtocol(error.to_string().into());
        let session = self.seats.get(&seat).expect("authorized session exists");
        if let Some(host) = ceiling
            && announced > host
        {
            return Err(remote(ReadyFrameError::BeyondHost {
                seat,
                announced,
                host,
            }));
        }
        match session.snapshot_frame {
            Some(snapshot) if announced > snapshot => {
                return Err(remote(ReadyFrameError::BeyondSnapshot {
                    seat,
                    announced,
                    snapshot,
                }));
            }
            Some(_) => {}
            None => return Err(remote(ReadyFrameError::NoSnapshot { seat, announced })),
        }
        self.seats
            .get_mut(&seat)
            .expect("authorized session exists")
            .ready_frame = Some(announced);
        Ok(())
    }

    pub(super) fn owner_seats(&self) -> HashMap<PeerOwner, u8> {
        let mut owners = self
            .disconnected_seats
            .iter()
            .map(|(&owner, reservation)| (owner, reservation.seat))
            .collect::<HashMap<_, _>>();
        let mut occupied = owners.values().copied().collect::<HashSet<_>>();
        assert_eq!(
            occupied.len(),
            owners.len(),
            "duplicate retained seat ownership"
        );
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
        owners
    }

    pub(super) fn new(expected_players: u32) -> Self {
        Self {
            seats: HashMap::new(),
            disconnected_seats: HashMap::new(),
            next_session_generation: 1,
            expected_players,
        }
    }

    /// A continuation is a new transport generation: its restored
    /// reservations start a fresh reconnect window.
    pub(super) fn from_continuation(continuation: &HostSessionContinuation) -> Self {
        let expires_at = web_time::Instant::now() + SEAT_RESERVATION_TTL;
        Self {
            seats: HashMap::new(),
            disconnected_seats: continuation
                .owner_seats
                .iter()
                .map(|(&owner, &seat)| (owner, SeatReservation { seat, expires_at }))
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
                    .map(|reservation| reservation.seat)
            })
    }

    /// Drop reservations whose reconnect window closed, except `protected`
    /// seats a pending transition still awaits. Returns the removed
    /// `(owner, seat)` pairs sorted by seat.
    pub(super) fn expire_reservations(
        &mut self,
        now: web_time::Instant,
        protected: &HashSet<u8>,
    ) -> Vec<(PeerOwner, u8)> {
        let mut expired = Vec::new();
        self.disconnected_seats.retain(|&owner, reservation| {
            let keep = reservation.expires_at > now || protected.contains(&reservation.seat);
            if !keep {
                expired.push((owner, reservation.seat));
            }
            keep
        });
        expired.sort_unstable_by_key(|&(_, seat)| seat);
        expired
    }

    /// Lowest seat number that neither an active session nor a reservation
    /// holds. Callers expire stale reservations first so their numbers return
    /// to this pool.
    fn free_seat(&self) -> Option<u8> {
        (1..=u8::MAX)
            .filter(|seat| u32::from(*seat) < self.expected_players)
            .find(|seat| {
                !self.seats.contains_key(seat)
                    && !self
                        .disconnected_seats
                        .values()
                        .any(|reservation| reservation.seat == *seat)
            })
    }

    /// Claim this owner's active or reserved seat, or the lowest free seat.
    /// Callers expire reservations first so a stale one does not hold capacity.
    pub(super) fn claim_seat(
        &mut self,
        owner: PeerOwner,
        nickname: &str,
        tx: Sender<super::peer_limits::QueuedFrame>,
    ) -> Result<SeatClaim, MultiplayerError> {
        // Prepare the fallible generation counter before consuming a retained
        // reservation. Failed claims must leave ownership intact.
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
        } else if let Some(reservation) = self.disconnected_seats.remove(&owner) {
            assert!(
                !self.seats.contains_key(&reservation.seat),
                "retained seat already has an active owner"
            );
            (reservation.seat, SeatClaimKind::Reconnect)
        } else {
            let seat = self.free_seat().ok_or_else(|| {
                MultiplayerError::Handshake(
                    format!(
                        "multiplayer session already has its configured {} players",
                        self.expected_players
                    )
                    .into(),
                )
            })?;
            (seat, SeatClaimKind::Fresh)
        };
        self.next_session_generation = next_generation;
        let (sim_connected, connect_target_frame, connect_nickname) = self
            .seats
            .get(&seat)
            .map(|session| {
                (
                    session.sim_connected,
                    session.connect_target_frame,
                    session.connect_nickname.clone(),
                )
            })
            .unwrap_or((false, None, None));
        self.seats.insert(
            seat,
            ServerSeat {
                sender: Some(PeerWriter::new(
                    seat,
                    generation,
                    tx,
                    Arc::new(Semaphore::new(super::peer_limits::PEER_WRITER_QUEUE_BYTES)),
                )),
                budget: PeerBudget::full(),
                nickname: nickname.to_owned(),
                owner,
                claim_kind: kind,
                generation,
                ready_frame: None,
                snapshot_frame: None,
                sim_connected,
                connect_target_frame,
                connect_nickname,
            },
        );
        Ok(SeatClaim {
            seat,
            generation,
            kind,
        })
    }

    pub(super) fn release_seat_if_owner(
        &mut self,
        seat: u8,
        owner: PeerOwner,
        generation: u64,
    ) -> Option<bool> {
        let session = self.seats.get(&seat)?;
        if session.generation != generation || session.owner != owner {
            return None;
        }
        let session = self
            .seats
            .remove(&seat)
            .expect("matched active seat exists");
        assert!(
            self.disconnected_seats
                .insert(
                    owner,
                    SeatReservation {
                        seat,
                        expires_at: web_time::Instant::now() + SEAT_RESERVATION_TTL,
                    },
                )
                .is_none(),
            "released owner must not already hold a disconnected reservation"
        );
        Some(session.sim_connected)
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

    /// The claimed generation's inbound budget, if that seat is still active.
    pub(super) fn budget_mut(&mut self, seat: u8) -> Option<&mut PeerBudget> {
        self.seats.get_mut(&seat).map(|session| &mut session.budget)
    }
}

#[cfg(test)]
mod tests {
    use super::super::peer_limits::{PEER_WRITER_QUEUE_FRAMES, QueuedFrame};
    use super::super::{ServerPeers, maybe_begin_sim_locked};
    use super::*;
    use std::collections::{HashMap, HashSet};
    use tokio::sync::mpsc::{Receiver as FrameReceiver, Sender as FrameSender, channel};
    fn test_writer() -> (FrameSender<QueuedFrame>, FrameReceiver<QueuedFrame>) {
        channel(PEER_WRITER_QUEUE_FRAMES)
    }
    fn claim_test_seat(peers: &mut ServerPeers, seat: u8) {
        let (sender, _receiver) = test_writer();
        let claim = peers
            .sessions
            .claim_seat(PeerOwner::Native([seat; 32]), "test peer", sender)
            .unwrap();
        assert_eq!(claim.seat, seat);
    }

    #[test]
    fn every_claimed_seat_owns_exactly_one_budget() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = test_writer();
        let claim = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert!(sessions.budget_mut(claim.seat).is_some());
        assert_eq!(
            sessions.release_seat_if_owner(claim.seat, owner, claim.generation),
            Some(false)
        );
        assert!(
            sessions.budget_mut(claim.seat).is_none(),
            "the budget is dropped with the seat it belongs to"
        );
    }

    #[test]
    fn stale_admission_and_readiness_cannot_mutate_a_replacement_session() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = test_writer();
        let first = sessions.claim_seat(owner, "first", sender).unwrap();
        sessions.record_snapshot_sent(first.seat, 10);
        sessions
            .record_ready(first.seat, first.generation, 10, None)
            .unwrap();
        let (sender, _replacement_receiver) = test_writer();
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
                .record_ready(first.seat, first.generation, 20, None)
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
        sessions.record_snapshot_sent(replacement.seat, 30);
        sessions
            .record_ready(replacement.seat, replacement.generation, 30, None)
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
                .record_ready(replacement.seat, replacement.generation, 40, None)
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
            let (sender, receiver) = test_writer();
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
        let (sender, _receiver) = test_writer();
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
            claim_test_seat(&mut peers, seat);
            peers.sessions.connect_sim_seat(seat);
        }
        let generation = *peers.sessions.generation(&1).unwrap();
        peers.readiness.host_frame = Some(10);
        peers.sessions.record_snapshot_sent(1, 10);
        peers
            .sessions
            .record_ready(1, generation, 10, Some(10))
            .unwrap();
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
            peers.readiness.commit(0),
            10,
            "the release is the host frame, whatever the ready peer reported"
        );
        assert_eq!(peers.readiness.begun, Some((10, 0)));
        assert_eq!(
            peers.sessions.senders().count(),
            1,
            "only the ready peer keeps a writer to receive BeginSim"
        );
    }

    #[test]
    fn registry_detachment_and_replacement_preserve_ownership_but_reset_readiness() {
        let mut peers = ServerPeers::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = test_writer();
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

        let (sender, _replacement_receiver) = test_writer();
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
        assert_eq!(
            frame, 10,
            "the release is the host frame, not a peer's ready frame"
        );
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
        let (sender, _reconnect_receiver) = test_writer();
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
        peers.readiness.host_frame = Some(12);
        for seat in [1, 2] {
            claim_test_seat(&mut peers, seat);
            peers.sessions.record_snapshot_sent(seat, 12);
            peers
                .sessions
                .record_ready(seat, u64::from(seat), 10 + u32::from(seat), Some(12))
                .unwrap();
        }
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
        peers.sessions.record_ready(1, 1, 11, Some(12)).unwrap();
        assert!(maybe_begin_sim_locked(&mut peers, 0).unwrap().is_none());
        peers.sessions.record_ready(2, 2, 12, Some(12)).unwrap();
        let (frame, _, senders) = maybe_begin_sim_locked(&mut peers, 0).unwrap().unwrap();
        assert_eq!(frame, 12);
        assert_eq!(senders.len(), 2);
        assert_eq!(peers.sessions.detach_all_writers().len(), 2);
        assert_eq!(peers.sessions.owner_seats().len(), 2);
        assert_eq!(peers.sessions.sim_connected_seats().count(), 2);
    }

    #[test]
    fn ready_frame_beyond_the_sent_snapshot_is_refused_and_leaves_readiness_unset() {
        let mut sessions = PeerSessions::new(2);
        let (sender, _receiver) = test_writer();
        let claim = sessions
            .claim_seat(PeerOwner::Native([1; 32]), "peer", sender)
            .unwrap();
        sessions.record_snapshot_sent(claim.seat, 12);
        let error = sessions
            .record_ready(claim.seat, claim.generation, 13, None)
            .unwrap_err();
        assert!(
            error.to_string().contains("beyond the snapshot frame 12"),
            "{error}"
        );
        assert_eq!(sessions.ready_frame(claim.seat), None);
        assert!(sessions.readiness().all(|(_, _, ready)| ready.is_none()));
        sessions
            .record_ready(claim.seat, claim.generation, 12, None)
            .unwrap();
        assert_eq!(sessions.ready_frame(claim.seat), Some(12));
    }

    #[test]
    fn ready_frame_above_the_host_ceiling_is_refused_until_the_barrier_releases() {
        let mut sessions = PeerSessions::new(2);
        let (sender, _receiver) = test_writer();
        let claim = sessions
            .claim_seat(PeerOwner::Native([2; 32]), "peer", sender)
            .unwrap();
        sessions.record_snapshot_sent(claim.seat, 54);
        let error = sessions
            .record_ready(claim.seat, claim.generation, 54, Some(10))
            .unwrap_err();
        assert!(
            error.to_string().contains("beyond the host frame 10"),
            "{error}"
        );
        assert_eq!(sessions.ready_frame(claim.seat), None);
        // After release the host frame is historical: the D26 reconnect shape.
        sessions
            .record_ready(claim.seat, claim.generation, 54, None)
            .unwrap();
        assert_eq!(sessions.ready_frame(claim.seat), Some(54));
    }

    #[test]
    fn ready_frame_before_any_snapshot_is_refused() {
        let mut sessions = PeerSessions::new(2);
        let (sender, _receiver) = test_writer();
        let claim = sessions
            .claim_seat(PeerOwner::Native([3; 32]), "peer", sender)
            .unwrap();
        let error = sessions
            .record_ready(claim.seat, claim.generation, 0, None)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("before the host sent it a snapshot"),
            "{error}"
        );
        assert_eq!(sessions.ready_frame(claim.seat), None);
    }

    #[test]
    fn registry_rejects_readiness_without_an_authenticated_session() {
        let mut peers = ServerPeers::new(2);
        assert!(
            peers
                .sessions
                .record_ready(1, 1, 10, None)
                .unwrap_err()
                .to_string()
                .contains("has no active authenticated session")
        );
        claim_test_seat(&mut peers, 1);
        peers.sessions.record_snapshot_sent(1, 20);
        peers.sessions.record_ready(1, 1, 20, None).unwrap();
        let session = &peers.sessions.seats[&1];
        let (owner, generation) = (session.owner, session.generation);
        assert_eq!(
            peers.sessions.release_seat_if_owner(1, owner, generation),
            Some(false)
        );
        assert!(
            peers
                .sessions
                .record_ready(1, 1, 30, None)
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
            let (sender, _receiver) = test_writer();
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
            let free_seat = peers.sessions.free_seat();
            peers.sessions.next_session_generation = u64::MAX;
            for candidate in [owner, PeerOwner::Native([8; 32])] {
                let (sender, _receiver) = test_writer();
                assert!(
                    peers
                        .sessions
                        .claim_seat(candidate, "failed", sender)
                        .unwrap_err()
                        .to_string()
                        .contains("generation overflow")
                );
                assert_eq!(peers.sessions.owner_seats(), owners);
                assert_eq!(peers.sessions.free_seat(), free_seat);
                assert_eq!(peers.sessions.next_session_generation, u64::MAX);
                assert_eq!(
                    peers.sessions.generation(&first.seat).copied(),
                    (!release).then_some(first.generation)
                );
            }
        }
    }

    #[test]
    fn abandoned_seat_reservation_is_reclaimed_by_a_new_owner() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let successor = PeerOwner::Native([8; 32]);
        let (sender, _receiver) = test_writer();
        let claim = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner(claim.seat, owner, claim.generation),
            Some(false)
        );
        let (sender, _receiver) = test_writer();
        let refused = sessions
            .claim_seat(successor, "successor", sender)
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("already has its configured 2 players"),
            "{refused}"
        );

        let expired = sessions.expire_reservations(
            web_time::Instant::now() + SEAT_RESERVATION_TTL + std::time::Duration::from_secs(1),
            &HashSet::new(),
        );
        assert_eq!(expired, vec![(owner, claim.seat)]);
        assert_eq!(sessions.owner_seat(owner), None);

        let (sender, _receiver) = test_writer();
        let reclaimed = sessions.claim_seat(successor, "successor", sender).unwrap();
        assert_eq!(reclaimed.seat, claim.seat);
        assert_eq!(reclaimed.kind, SeatClaimKind::Fresh);
        assert_eq!(
            sessions.owner_seats(),
            HashMap::from([(successor, reclaimed.seat)])
        );
    }

    #[test]
    fn live_reservation_keeps_the_seat_through_the_reconnect_budget() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let other = PeerOwner::Native([8; 32]);
        let (sender, _receiver) = test_writer();
        let first = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner(first.seat, owner, first.generation),
            Some(false)
        );
        assert!(
            sessions
                .expire_reservations(web_time::Instant::now(), &HashSet::new())
                .is_empty()
        );
        let (sender, _receiver) = test_writer();
        let reconnect = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(reconnect.kind, SeatClaimKind::Reconnect);
        assert_eq!(reconnect.seat, first.seat);
        let (sender, _receiver) = test_writer();
        assert!(sessions.claim_seat(other, "other", sender).is_err());
    }

    #[test]
    fn expired_reservation_returns_its_seat_number_to_the_pool() {
        let mut sessions = PeerSessions::new(3);
        let first = PeerOwner::Native([1; 32]);
        let second = PeerOwner::Native([2; 32]);
        let third = PeerOwner::Native([3; 32]);
        let (sender, _receiver) = test_writer();
        let one = sessions.claim_seat(first, "one", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner(one.seat, first, one.generation),
            Some(false)
        );
        let (sender, _receiver) = test_writer();
        let two = sessions.claim_seat(second, "two", sender).unwrap();
        assert_eq!(two.seat, 2, "the reservation still holds seat 1");
        assert_eq!(
            sessions.expire_reservations(
                web_time::Instant::now() + SEAT_RESERVATION_TTL + std::time::Duration::from_secs(1),
                &HashSet::new(),
            ),
            vec![(first, one.seat)]
        );
        let (sender, _receiver) = test_writer();
        let three = sessions.claim_seat(third, "three", sender).unwrap();
        assert_eq!(three.seat, 1, "the expired reservation's number is reused");
        assert_eq!(three.kind, SeatClaimKind::Fresh);
    }

    #[test]
    fn transition_awaited_reservation_survives_its_deadline() {
        let mut sessions = PeerSessions::new(2);
        let owner = PeerOwner::Native([7; 32]);
        let (sender, _receiver) = test_writer();
        let claim = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(
            sessions.release_seat_if_owner(claim.seat, owner, claim.generation),
            Some(false)
        );
        let after_deadline =
            web_time::Instant::now() + SEAT_RESERVATION_TTL + std::time::Duration::from_secs(1);
        assert!(
            sessions
                .expire_reservations(after_deadline, &HashSet::from([claim.seat]))
                .is_empty()
        );
        assert_eq!(
            sessions.expire_reservations(after_deadline, &HashSet::new()),
            vec![(owner, claim.seat)]
        );
    }

    #[test]
    fn continuation_reservations_renew_with_the_replacement_transport() {
        let owner = PeerOwner::Native([7; 32]);
        let continuation = HostSessionContinuation {
            host_endpoint_id: iroh::SecretKey::from_bytes(&[3; 32]).public(),
            session_id: robin_engine::multiplayer::MultiplayerSessionId([4; 32]),
            expected_players: 2,
            owner_seats: HashMap::from([(owner, 1)]),
            relay_url: None,
        };
        let mut sessions = PeerSessions::from_continuation(&continuation);
        let (sender, _receiver) = test_writer();
        let claim = sessions.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(claim.seat, 1);
        assert_eq!(claim.kind, SeatClaimKind::Reconnect);

        // A reservation that outlived its window returns the seat to the pool.
        let mut stale = PeerSessions::from_continuation(&continuation);
        stale
            .disconnected_seats
            .get_mut(&owner)
            .expect("restored reservation")
            .expires_at = web_time::Instant::now();
        assert_eq!(
            stale.expire_reservations(web_time::Instant::now(), &HashSet::new()),
            vec![(owner, 1)]
        );
        let (sender, _receiver) = test_writer();
        let recycled = stale.claim_seat(owner, "peer", sender).unwrap();
        assert_eq!(recycled.seat, 1);
        assert_eq!(recycled.kind, SeatClaimKind::Fresh);
    }

    #[test]
    fn registry_serialization_cannot_restore_a_writer() {
        let mut peers = ServerPeers::new(2);
        claim_test_seat(&mut peers, 1);
        let encoded = serde_json::to_string(&peers.sessions.seats[&1]).unwrap();
        let decoded: ServerSeat = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.sender.is_none());
        assert_eq!(decoded.owner, peers.sessions.seats[&1].owner);
        assert_eq!(decoded.generation, peers.sessions.seats[&1].generation);
    }
}
