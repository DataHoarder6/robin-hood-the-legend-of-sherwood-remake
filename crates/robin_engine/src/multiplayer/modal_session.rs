//! Session-owned modal identities, acknowledgements and durable decisions.
//! Widgets are projections of this state; transport delivery and rendering
//! may run at different rates, including while the simulation is paused.

use super::*;

// Terminal pages are driven by the mission outcome, not script-effect delivery.
// Their occurrence identity must survive different peer presentation clocks.
pub(super) fn is_terminal_summary(kind: &ModalKind) -> bool {
    matches!(
        kind,
        ModalKind::FinalDebriefing { .. }
            | ModalKind::MissionState {
                kind: crate::player_command::MissionStateModalKind::EndState { .. }
            }
    )
}

fn requires_modal_acknowledgements(kind: &ModalKind) -> bool {
    is_shared_story_modal(kind) || is_terminal_summary(kind)
}

/// How long a shared page waits for a participant's acknowledgement before the
/// host continues without it. Bounded waits keep one frozen or departed peer
/// from freezing every other participant at a modal barrier.
pub const MODAL_ACK_BUDGET_MS: u64 = 300_000;

/// Events the modal inbox may hold before `defer_modal_event` refuses more.
/// The drain stops consuming the transport when it is reached, so peer traffic
/// is bounded by this, not by the sender.
pub const MAX_MODAL_INBOX: usize = 64;
/// Presentation requests retained per seat, and for all seats together.
pub const MAX_VISIBLE_MODAL_REQUESTS_PER_SEAT: usize = 4;
pub const MAX_VISIBLE_MODAL_REQUESTS: usize =
    crate::coop::MAX_PLAYERS * MAX_VISIBLE_MODAL_REQUESTS_PER_SEAT;
/// Local proposals retained for reconnect resend.
pub const MAX_LOCAL_MODAL_PROPOSALS: usize = crate::coop::MAX_PLAYERS;
/// Host-announced openings awaiting their boundary.
pub const MAX_PENDING_MODAL_OPENINGS: usize = crate::coop::MAX_PLAYERS * 2;
/// Authoritative decisions retained for late surfaces.
pub const MAX_MODAL_DECISIONS: usize = crate::coop::MAX_PLAYERS * 2;

#[derive(Debug, Serialize, Deserialize)]
struct ModalOccurrenceState {
    kind: ModalKind,
    next_occurrence: u64,
    active: Option<ModalInstanceId>,
    pending: std::collections::VecDeque<ModalInstanceId>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ModalVotes {
    instance: ModalInstanceId,
    kind: ModalKind,
    seats: [bool; crate::coop::MAX_PLAYERS],
    host_result: Option<DialogResult>,
}

#[derive(Debug)]
pub(super) struct ModalSyncState {
    pub(super) session_id: Option<MultiplayerSessionId>,
    occurrences: Vec<ModalOccurrenceState>,
    inbox: std::collections::VecDeque<NetEvent>,
    visible_requests: std::collections::VecDeque<VisibleModalRequest>,
    /// The configured roster. It decides which seats a vote may come from and
    /// who is announced, never who a page waits for — a roster seat can be
    /// outside the simulation.
    required_players: u8,
    /// The seats this session's simulation actually contains. A shared page
    /// awaits these and only these (`session_seats`, and the rule it implements
    /// is stated once on [`SessionSeats`]).
    session_seats: SessionSeats,
    votes: Vec<ModalVotes>,
    player_names: Vec<String>,
    announced: Vec<(ModalInstanceId, ModalKind)>,
    decisions: Vec<ModalDecision>,
    local_proposals: Vec<ModalProposal>,
    pending_openings: Vec<ModalProgress>,
    emitted: std::collections::BTreeMap<u32, Vec<ModalKind>>,
    /// When the host first saw each page blocked on acknowledgements. Cleared
    /// when the page is decided or retired.
    ack_waits: Vec<(ModalInstanceId, u64)>,
}

impl ModalSyncState {
    pub(super) fn new(session_seats: SessionSeats) -> Self {
        Self {
            session_id: None,
            occurrences: Vec::new(),
            inbox: std::collections::VecDeque::new(),
            visible_requests: std::collections::VecDeque::new(),
            required_players: 0,
            session_seats,
            votes: Vec::new(),
            player_names: Vec::new(),
            announced: Vec::new(),
            decisions: Vec::new(),
            local_proposals: Vec::new(),
            pending_openings: Vec::new(),
            emitted: std::collections::BTreeMap::new(),
            ack_waits: Vec::new(),
        }
    }

    /// Seats a shared page awaits: the ones this session's simulation contains.
    /// The roster is not consulted — awaiting a seat that cannot see the page
    /// is the wait an absent peer used to turn into a stall.
    fn await_seats(&self) -> u32 {
        self.session_seats.mask()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModalPublication {
    HostDecisionQueued,
    ClientProposalQueued,
    HostVoteQueued,
}

/// Process binding to the session journal, not persisted game state. The
/// deterministic effect-delivery boundary reserves identities before any widget
/// is created. Clones share the same owner; they do not copy its counters.
#[derive(Clone)]
pub struct ModalEffectAdmission {
    state: Arc<Mutex<ModalSyncState>>,
    frame: FrameCursor,
}

impl ModalEffectAdmission {
    pub fn discard_pending(&self) -> Result<(), String> {
        let mut sync = self.state.lock().map_err(|_| "modal state lock poisoned")?;
        for state in &mut sync.occurrences {
            state.pending.clear();
        }
        sync.emitted.clear();
        Ok(())
    }

    pub fn admit(&self, kinds: &[ModalKind]) -> Result<(), String> {
        let mut sync = self.state.lock().map_err(|_| "modal state lock poisoned")?;
        let frame = self.frame.load(Ordering::Relaxed);
        Self::admit_at(&mut sync, frame, kinds)
    }

    fn admit_at(sync: &mut ModalSyncState, frame: u32, kinds: &[ModalKind]) -> Result<(), String> {
        let session_id = sync.session_id.ok_or("modal session is not installed")?;
        for kind in kinds.iter().filter(|kind| is_shared_story_modal(kind)) {
            if !sync.occurrences.iter().any(|state| state.kind == *kind) {
                sync.occurrences.push(ModalOccurrenceState {
                    kind: kind.clone(),
                    next_occurrence: 0,
                    active: None,
                    pending: Default::default(),
                });
            }
            let state = sync
                .occurrences
                .iter_mut()
                .find(|state| state.kind == *kind)
                .unwrap();
            state.next_occurrence = state
                .next_occurrence
                .checked_add(1)
                .ok_or("modal occurrence overflow")?;
            state.pending.push_back(ModalInstanceId {
                session_id,
                opened_frame: frame,
                occurrence: state.next_occurrence,
            });
            sync.emitted.entry(frame).or_default().push(kind.clone());
        }
        Ok(())
    }

    /// Rebuilding engine history must not reopen already-admitted stories.
    /// Match occurrences across the corrected interval, not just within a
    /// frame: a late input can move the same script event to an earlier tick.
    /// Already-presented effects remain committed session facts. Recover only
    /// additional occurrences, preserving multiplicity for repeated text ids.
    pub fn reconcile_frames(
        &self,
        start: u32,
        end: u32,
        frames: &[(u32, Vec<ModalKind>)],
    ) -> Result<Vec<ModalKind>, String> {
        let mut sync = self.state.lock().map_err(|_| "modal state lock poisoned")?;
        if start > end {
            return Err("reversed modal reconciliation interval".into());
        }
        let mut previous: Vec<_> = sync
            .emitted
            .range(start..end)
            .flat_map(|(frame, kinds)| kinds.iter().cloned().map(move |kind| (*frame, kind)))
            .collect();
        let mut recovered = Vec::new();
        for (frame, kinds) in frames
            .iter()
            .filter(|(frame, _)| *frame >= start && *frame < end)
        {
            for kind in kinds.iter().filter(|kind| is_shared_story_modal(kind)) {
                if let Some(index) = previous.iter().position(|(_, old)| old == kind) {
                    let (old_frame, _) = previous.remove(index);
                    if old_frame != *frame {
                        let old = sync
                            .emitted
                            .get_mut(&old_frame)
                            .expect("matched effect frame");
                        let index = old
                            .iter()
                            .position(|old| old == kind)
                            .expect("matched effect occurrence");
                        old.remove(index);
                        sync.emitted.entry(*frame).or_default().push(kind.clone());
                    }
                } else {
                    Self::admit_at(&mut sync, *frame, std::slice::from_ref(kind))?;
                    recovered.push(kind.clone());
                }
            }
        }
        Ok(recovered)
    }
}

/// Transport recovery view of session control, delivered after the engine
/// snapshot on reconnect. Existing wire messages carry the state so save and
/// replay encodings remain unchanged. Keep the latest completed occurrence per
/// kind as a tombstone for a client whose old surface is still open.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ModalRecoveryState {
    active: Vec<ModalProgress>,
    completed: Vec<ModalDecision>,
}

impl ModalRecoveryState {
    pub fn observe_progress(&mut self, progress: ModalProgress) {
        if self.completed.iter().any(|decision| {
            decision.kind == progress.kind
                && decision.instance.occurrence >= progress.instance.occurrence
        }) {
            return;
        }
        if let Some(old) = self
            .active
            .iter_mut()
            .find(|old| old.kind == progress.kind && old.instance == progress.instance)
        {
            for (accepted, incoming) in old.accepted.iter_mut().zip(progress.accepted) {
                *accepted |= incoming;
            }
            old.player_names = progress.player_names;
        } else {
            self.active.push(progress);
        }
    }

    pub fn observe_decision(&mut self, decision: ModalDecision) {
        self.active
            .retain(|old| old.kind != decision.kind || old.instance != decision.instance);
        if self.completed.iter().any(|old| {
            old.kind == decision.kind && old.instance.occurrence >= decision.instance.occurrence
        }) {
            return;
        }
        self.completed.retain(|old| old.kind != decision.kind);
        self.completed.push(decision);
    }

    pub fn messages(&self) -> Vec<NetMsg> {
        self.completed
            .iter()
            .cloned()
            .map(NetMsg::ModalDecision)
            .chain(self.active.iter().cloned().map(NetMsg::ModalProgress))
            .collect()
    }
}

impl NetChannels {
    pub fn modal_effect_admission(&self) -> ModalEffectAdmission {
        ModalEffectAdmission {
            state: self.modal_sync.clone(),
            frame: self.frame_cursor.clone(),
        }
    }

    /// Submit a local UI/replay-adapter outcome to the session owner. A local
    /// click acknowledges a story; it cannot bypass the admitted roster.
    pub fn submit_modal_outcome(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
        result: DialogResult,
        is_host: bool,
    ) -> Result<ModalPublication, String> {
        if !is_host {
            self.propose_modal_dismiss(instance, kind.clone(), result)?;
            return Ok(ModalPublication::ClientProposalQueued);
        }
        if requires_modal_acknowledgements(kind)
            && !matches!(result, DialogResult::Restart | DialogResult::Load { .. })
        {
            self.record_modal_vote(instance, kind, PlayerId::HOST, result)?;
            if self.resolve_modal_consensus(instance, kind)?.is_none() {
                self.publish_modal_progress(instance, kind)?;
                return Ok(ModalPublication::HostVoteQueued);
            }
        } else {
            self.decide_modal_dismiss(instance, kind.clone(), result)?;
        }
        Ok(ModalPublication::HostDecisionQueued)
    }

    /// Room for one more event in both presentation queues, so the drain can
    /// consume without ever overflowing either.
    fn modal_drain_has_capacity(&self) -> Result<bool, String> {
        let inbox = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .inbox
            .len();
        if inbox >= MAX_MODAL_INBOX {
            return Ok(false);
        }
        let deferred = self
            .deferred_events
            .lock()
            .map_err(|_| "multiplayer deferred event queue poisoned")?
            .len();
        Ok(deferred < MAX_DEFERRED_EVENTS)
    }

    /// Process control traffic independently of any modal widget. This is also
    /// callable from blocking menu adapters; unmatched simulation events remain
    /// available to the normal session drain.
    ///
    /// `expired` reports each page the host continued past without every
    /// acknowledgement, at the instant that decision is made. Reporting inline
    /// keeps the fact with its owner: a modal surface that never binds cannot
    /// drop it, and the session records it whether or not anyone is showing the
    /// page.
    pub fn service_modal_session(
        &self,
        is_host: bool,
        now_ms: u64,
        expired: &mut dyn FnMut(ModalInstanceId, &ModalKind, &[u8]),
    ) -> Result<(), String> {
        // Stop before either presentation queue would overflow: the events stay
        // in the bounded transport channel and the next service call sees
        // them. Nothing is dropped.
        while self.modal_drain_has_capacity()? {
            let Ok(event) = self.try_recv_modal_event() else {
                break;
            };
            match event {
                NetEvent::ModalProposal { from, mut proposal } if is_host => {
                    if proposal.instance.session_id != self.session_id()? {
                        return Err("modal acknowledgement belongs to another session".into());
                    }
                    if self
                        .modal_decision(proposal.instance, &proposal.kind)?
                        .is_some()
                    {
                        continue; // An acknowledgement retransmitted after completion.
                    }
                    if !self.modal_instance_is_active(proposal.instance, &proposal.kind)? {
                        // A kind minted from the presenting seat's local
                        // cursor — and a shared story page the peer admitted
                        // and presented under its skewed stamp before the
                        // host announcement could be adopted whole —
                        // proposes under a different `opened_frame` stamp.
                        // Rebind to the host's active instance for the same
                        // session/kind/occurrence (the peer's actual outcome
                        // is still recorded, under the host key) instead of
                        // deferring or erroring it forever: an erroring
                        // service call publishes no decision, and the peer's
                        // terminal page never opens (H39 mission 24).
                        match self
                            .active_instance_for_occurrence(proposal.instance, &proposal.kind)?
                        {
                            Some(host_instance) => {
                                proposal.instance = host_instance;
                            }
                            None => {
                                self.defer_modal_event(NetEvent::ModalProposal { from, proposal })?;
                                continue;
                            }
                        }
                    }
                    // Every client outcome acknowledges that the page was
                    // read. The host still chooses whether to continue, load,
                    // or restart, even when peers request different actions.
                    if requires_modal_acknowledgements(&proposal.kind) {
                        self.record_modal_vote(
                            proposal.instance,
                            &proposal.kind,
                            from,
                            proposal.result,
                        )?;
                        if self
                            .unanimous_modal_result(proposal.instance, &proposal.kind)?
                            .is_none()
                            && let Err(error) =
                                self.publish_modal_progress(proposal.instance, &proposal.kind)
                        {
                            tracing::error!(%error, "modal progress publication failed; retaining acknowledgement");
                        }
                    }
                    self.record_visible_modal_request(VisibleModalRequest {
                        from,
                        instance: proposal.instance,
                        kind: proposal.kind,
                        result: proposal.result,
                        requested_frame: proposal.requested_frame,
                    })?;
                }
                NetEvent::ModalDecision(decision) => {
                    if is_host {
                        return Err("host received a remote authoritative modal decision".into());
                    }
                    self.retain_modal_decision(decision)?;
                }
                NetEvent::ModalProgress(progress) => {
                    if progress.instance.session_id != self.session_id()? {
                        return Err("modal progress belongs to another session".into());
                    }
                    if is_host {
                        // The transport supplies authenticated roster names.
                        self.set_modal_player_names(progress.player_names);
                    } else if self
                        .modal_decision(progress.instance, &progress.kind)?
                        .is_none()
                    {
                        self.apply_modal_progress(&progress)?;
                        // Admission consumes this opening once its boundary is reached.
                        if is_shared_story_modal(&progress.kind)
                            && !self.modal_instance_is_active(progress.instance, &progress.kind)?
                        {
                            let mut sync = self
                                .modal_sync
                                .lock()
                                .map_err(|_| "modal state lock poisoned")?;
                            sync.pending_openings.retain(|old| {
                                old.instance != progress.instance || old.kind != progress.kind
                            });
                            if sync.pending_openings.len() == MAX_PENDING_MODAL_OPENINGS {
                                // A later ModalProgress resends a dropped opening.
                                sync.pending_openings.remove(0);
                            }
                            sync.pending_openings.push(progress);
                        }
                    }
                }
                event @ NetEvent::ModalProposal { .. } => self.defer_modal_event(event)?,
                event => self
                    .try_defer_events(vec![event])
                    .map_err(|error| error.to_string())?,
            }
        }
        if is_host {
            self.expire_modal_acks(now_ms, expired)?;
            let active: Vec<_> = self
                .modal_sync
                .lock()
                .map_err(|_| "modal state lock poisoned")?
                .occurrences
                .iter()
                .filter_map(|state| state.active.map(|id| (id, state.kind.clone())))
                .collect();
            for (instance, kind) in active {
                if requires_modal_acknowledgements(&kind)
                    && let Err(error) = self.resolve_modal_consensus(instance, &kind)
                {
                    tracing::error!(%error, "modal decision publication failed; retaining consensus for retry");
                }
            }
        }
        Ok(())
    }

    /// Pages that are active but neither decided nor released. The host owns
    /// the wait; clients only display their own pending request.
    fn undecided_ack_pages(&self) -> Result<Vec<(ModalInstanceId, ModalKind)>, String> {
        let sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        Ok(sync
            .occurrences
            .iter()
            .filter_map(|state| {
                let instance = state.active?;
                if !requires_modal_acknowledgements(&state.kind) {
                    return None;
                }
                let decided = sync
                    .decisions
                    .iter()
                    .any(|decision| decision.instance == instance && decision.kind == state.kind);
                (!decided).then(|| (instance, state.kind.clone()))
            })
            .collect())
    }

    /// Time left before the host continues without the seats that have not
    /// acknowledged the page. `None` once the page is not waiting.
    pub fn modal_wait_remaining_ms(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
        now_ms: u64,
    ) -> Option<u64> {
        let sync = self.modal_sync.lock().ok()?;
        let started = sync
            .ack_waits
            .iter()
            .find(|(waiting, _)| *waiting == instance)?
            .1;
        let decided = sync
            .decisions
            .iter()
            .any(|decision| decision.instance == instance && decision.kind == *kind);
        if decided {
            return None;
        }
        Some(MODAL_ACK_BUDGET_MS.saturating_sub(now_ms.saturating_sub(started)))
    }

    /// Continue without participants that never acknowledged a shared page.
    ///
    /// Only peer seats are marked; the host still makes the decision, and no
    /// result is published until it does. A peer that reconnects later receives
    /// the durable decision rather than a second chance to block the session.
    fn expire_modal_acks(
        &self,
        now_ms: u64,
        expired: &mut dyn FnMut(ModalInstanceId, &ModalKind, &[u8]),
    ) -> Result<(), String> {
        let pages = self.undecided_ack_pages()?;
        // Reported after the state lock is released: the reporter belongs to
        // the process, not to this session's modal state, and a recorder that
        // took another lock under this one would nest session locks.
        let mut expired_now = Vec::new();
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        sync.ack_waits
            .retain(|(instance, _)| pages.iter().any(|(page, _)| page == instance));
        for (instance, kind) in pages {
            let started = match sync
                .ack_waits
                .iter()
                .find(|(waiting, _)| *waiting == instance)
            {
                Some((_, started)) => *started,
                None => {
                    sync.ack_waits.push((instance, now_ms));
                    continue;
                }
            };
            if now_ms.saturating_sub(started) < MODAL_ACK_BUDGET_MS {
                continue;
            }
            let await_seats = sync.await_seats();
            if !sync
                .votes
                .iter()
                .any(|vote| vote.instance == instance && vote.kind == kind)
            {
                sync.votes.push(ModalVotes {
                    instance,
                    kind: kind.clone(),
                    seats: [false; crate::coop::MAX_PLAYERS],
                    host_result: None,
                });
            }
            let vote = sync
                .votes
                .iter_mut()
                .find(|vote| vote.instance == instance && vote.kind == kind)
                .expect("vote was just ensured");
            // The host still decides; only peer seats in the simulation are
            // marked, so the expiry can never claim a seat that could not have
            // seen the page.
            let missing = (1..crate::coop::MAX_PLAYERS as u8)
                .filter(|seat| seat_in_mask(await_seats, PlayerId(*seat)))
                .filter(|seat| !vote.seats[*seat as usize])
                .collect::<Vec<_>>();
            for seat in &missing {
                vote.seats[*seat as usize] = true;
            }
            sync.ack_waits.retain(|(id, _)| *id != instance);
            expired_now.push((instance, kind, missing));
        }
        drop(sync);
        for (instance, kind, missing) in &expired_now {
            expired(*instance, kind, missing);
        }
        Ok(())
    }

    fn modal_instance_is_active(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<bool, String> {
        Ok(self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .occurrences
            .iter()
            .any(|state| state.kind == *kind && state.active == Some(instance)))
    }

    /// The active instance for the same session, kind and occurrence,
    /// ignoring the `opened_frame` stamp. A non-shared kind (e.g.
    /// LeaveMissionNow) is minted from the presenting seat's local
    /// frame cursor, so a peer one frame skewed at admission proposes
    /// under a different stamp than the host's admitted instance; the
    /// host (authority) rebinds that vote to its own instance instead
    /// of deferring it forever.
    fn active_instance_for_occurrence(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<Option<ModalInstanceId>, String> {
        Ok(self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .occurrences
            .iter()
            .filter(|state| state.kind == *kind)
            .filter_map(|state| state.active)
            .find(|active| {
                active.session_id == instance.session_id && active.occurrence == instance.occurrence
            }))
    }

    /// Decisions outlive the surface that displays them, so an early close or a
    /// reconnect cannot lose the result merely because no widget was polling.
    pub fn modal_decision(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<Option<DialogResult>, String> {
        let sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        // A kind minted from the presenting seat's local cursor, and a
        // shared story page presented under a skewed local stamp before
        // adoption could replace it, may differ from the deciding seat's
        // stamp by the admission skew. Occurrence identity (session,
        // kind, occurrence) still names the same page. Exact matching
        // remains for a decision that names a different occurrence.
        let same_page = |decision: &ModalDecision| {
            decision.kind == *kind
                && (decision.instance == instance
                    || (decision.instance.session_id == instance.session_id
                        && decision.instance.occurrence == instance.occurrence))
        };
        Ok(sync
            .decisions
            .iter()
            .find(|decision| same_page(decision))
            .filter(|decision| {
                requires_modal_acknowledgements(kind)
                    || decision.decision_frame <= self.current_frame()
            })
            .map(|decision| decision.result))
    }

    fn retain_modal_decision(&self, decision: ModalDecision) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        if Some(decision.instance.session_id) != sync.session_id
            || decision.decision_frame < decision.instance.opened_frame
        {
            return Err("invalid modal decision session or boundary".into());
        }
        if let Some(previous) = sync.decisions.iter().find(|previous| {
            previous.instance == decision.instance && previous.kind == decision.kind
        }) {
            if previous != &decision {
                return Err("conflicting authoritative modal decisions".into());
            }
            return Ok(());
        }
        // A decision older than the newest retained one for its kind is a
        // late duplicate: ignore it instead of letting it evict newer state.
        if sync
            .decisions
            .iter()
            .filter(|previous| previous.kind == decision.kind)
            .any(|previous| previous.instance.occurrence > decision.instance.occurrence)
        {
            return Ok(());
        }
        sync.local_proposals.retain(|proposal| {
            proposal.instance != decision.instance || proposal.kind != decision.kind
        });
        // Keep the newest decision per kind plus every decision a live surface
        // can still ask for, so the vector is bounded without losing a result
        // an open page or barrier awaits.
        let pinned = sync
            .occurrences
            .iter()
            .filter_map(|state| state.active)
            .chain(sync.votes.iter().map(|vote| vote.instance))
            .chain(sync.pending_openings.iter().map(|opening| opening.instance))
            .collect::<Vec<_>>();
        sync.decisions
            .retain(|old| old.kind != decision.kind || pinned.contains(&old.instance));
        if sync.decisions.len() >= MAX_MODAL_DECISIONS {
            let index = sync
                .decisions
                .iter()
                .position(|old| !pinned.contains(&old.instance))
                .ok_or("modal decision store is full of decisions still in use")?;
            sync.decisions.remove(index);
        }
        // Adopt the deciding seat's instance for this occurrence: a
        // non-shared page minted here from a skewed cursor must clear
        // its story barrier when the host decision names the same
        // occurrence under a different `opened_frame` stamp.
        let decided = decision.instance;
        for state in &mut sync.occurrences {
            if state.kind == decision.kind
                && state.active.is_some_and(|active| {
                    active.session_id == decided.session_id
                        && active.occurrence == decided.occurrence
                })
            {
                state.active = Some(decided);
            }
        }
        sync.decisions.push(decision);
        Ok(())
    }

    pub fn resolve_modal_consensus(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<Option<DialogResult>, String> {
        if let Some(result) = self.modal_decision(instance, kind)? {
            return Ok(Some(result));
        }
        let Some(result) = self.unanimous_modal_result(instance, kind)? else {
            return Ok(None);
        };
        self.decide_modal_dismiss(instance, kind.clone(), result)?;
        Ok(Some(result))
    }

    /// Session scheduler transition from pending to presented. The widget only
    /// reads this binding and never creates an occurrence or sends its opening.
    pub fn present_modal(
        &self,
        kind: &ModalKind,
        is_host: bool,
    ) -> Result<ModalInstanceId, String> {
        let instance = self.open_modal_instance(kind)?;
        if is_host && is_shared_story_modal(kind) {
            self.announce_modal_instance(instance, kind)?;
        }
        Ok(instance)
    }

    pub fn current_modal_instance(&self, kind: &ModalKind) -> Result<ModalInstanceId, String> {
        self.modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .occurrences
            .iter()
            .find(|state| state.kind == *kind)
            .and_then(|state| state.active)
            .ok_or_else(|| format!("no presented modal for {kind:?}"))
    }

    /// A batch may omit an unavailable page or abort its remaining pages.
    /// Retire exactly one unpresented reservation, leaving later batches intact.
    pub fn discard_pending_modal(&self, kind: &ModalKind) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        let state = sync
            .occurrences
            .iter_mut()
            .find(|state| state.kind == *kind)
            .ok_or_else(|| format!("no reserved story for {kind:?}"))?;
        state
            .pending
            .pop_front()
            .ok_or_else(|| format!("no pending story for {kind:?}"))?;
        Ok(())
    }

    /// Bind a presentation to an admitted story occurrence. Only non-story
    /// choice screens allocate here; story identities belong to effect delivery.
    pub fn open_modal_instance(&self, kind: &ModalKind) -> Result<ModalInstanceId, String> {
        let opened_frame = if is_terminal_summary(kind) {
            0
        } else {
            self.frame_cursor.load(Ordering::Relaxed)
        };
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        let session_id = sync
            .session_id
            .ok_or_else(|| "multiplayer session identity is not installed".to_string())?;
        if let Some(state) = sync
            .occurrences
            .iter_mut()
            .find(|state| state.kind == *kind)
        {
            if let Some(instance) = state.active {
                return Ok(instance);
            }
            if let Some(instance) = state.pending.pop_front() {
                state.active = Some(instance);
                return Ok(instance);
            }
            if is_shared_story_modal(kind) {
                return Err(format!("story widget has no admitted event for {kind:?}"));
            }
            state.next_occurrence = state
                .next_occurrence
                .checked_add(1)
                .ok_or_else(|| "multiplayer modal occurrence counter overflowed".to_string())?;
            let instance = ModalInstanceId {
                session_id,
                opened_frame,
                occurrence: state.next_occurrence,
            };
            state.active = Some(instance);
            return Ok(instance);
        }
        if is_shared_story_modal(kind) {
            return Err(format!("story widget has no admitted event for {kind:?}"));
        }
        let instance = ModalInstanceId {
            session_id,
            opened_frame,
            occurrence: 1,
        };
        sync.occurrences.push(ModalOccurrenceState {
            kind: kind.clone(),
            next_occurrence: 1,
            active: Some(instance),
            pending: Default::default(),
        });
        Ok(instance)
    }

    pub fn complete_modal_instance(
        &self,
        kind: &ModalKind,
        instance: ModalInstanceId,
    ) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        // Same occurrence identity as `modal_decision`: a non-shared
        // page decided under the host's stamp retires under the local
        // mint (retain has rebound `active` to the deciding stamp).
        let decided = sync.decisions.iter().any(|decision| {
            decision.kind == *kind
                && (decision.instance == instance
                    || (!is_shared_story_modal(kind)
                        && decision.instance.session_id == instance.session_id
                        && decision.instance.occurrence == instance.occurrence))
        });
        let state = sync
            .occurrences
            .iter_mut()
            .find(|state| state.kind == *kind)
            .ok_or_else(|| format!("no multiplayer modal occurrence exists for {kind:?}"))?;
        if state.active.is_none() && state.next_occurrence == instance.occurrence {
            return Ok(());
        }
        if state.active != Some(instance) {
            let same_page = !is_shared_story_modal(kind)
                && state.active.is_some_and(|active| {
                    active.session_id == instance.session_id
                        && active.occurrence == instance.occurrence
                });
            if decided && same_page {
                state.active = None;
                sync.votes
                    .retain(|vote| vote.instance != instance || vote.kind != *kind);
                return Ok(());
            }
            if decided {
                return Ok(());
            }
            return Err(format!(
                "multiplayer modal completion mismatch for {kind:?}: active={:?}, completed={instance:?}",
                state.active
            ));
        }
        state.active = None;
        sync.votes
            .retain(|vote| vote.instance != instance || vote.kind != *kind);
        Ok(())
    }

    /// Route a modal event out of the ordinary simulation drain and into the
    /// presentation-side modal inbox.
    pub fn defer_modal_event(&self, event: NetEvent) -> Result<(), String> {
        if !matches!(
            event,
            NetEvent::ModalProposal { .. }
                | NetEvent::ModalDecision { .. }
                | NetEvent::ModalProgress(_)
        ) {
            return Err("attempted to route a non-modal event into the modal inbox".to_string());
        }
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        if sync.inbox.len() >= MAX_MODAL_INBOX {
            return Err("modal inbox is full".to_string());
        }
        sync.inbox.push_back(event);
        Ok(())
    }

    pub fn try_recv_modal_event(&self) -> Result<NetEvent, std::sync::mpsc::TryRecvError> {
        if self.command_worker_closed.load(Ordering::Acquire) {
            return Err(std::sync::mpsc::TryRecvError::Disconnected);
        }
        if let Some(event) = self
            .modal_sync
            .lock()
            .expect("multiplayer modal event queue poisoned")
            .inbox
            .pop_front()
        {
            return Ok(event);
        }
        self.try_recv_transport_event()
    }

    /// The admitted lobby roster. It decides which seats a vote may come from
    /// and whether an opening needs announcing; the seats a page awaits are the
    /// simulation's (`SessionSeats`), which the transport publishes and which
    /// can shrink when a seat leaves.
    pub fn set_modal_player_count(&self, count: u8) {
        assert!((1..=crate::coop::MAX_PLAYERS as u8).contains(&count));
        self.modal_sync
            .lock()
            .expect("modal state lock poisoned")
            .required_players = count;
    }

    pub fn record_modal_vote(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
        seat: PlayerId,
        result: DialogResult,
    ) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        let count = sync.required_players.max(1);
        if seat.0 >= count {
            return Err(format!(
                "modal vote from seat {seat:?} outside admitted roster"
            ));
        }
        if !sync
            .votes
            .iter()
            .any(|vote| vote.instance == instance && vote.kind == *kind)
        {
            sync.votes.push(ModalVotes {
                instance,
                kind: kind.clone(),
                seats: [false; crate::coop::MAX_PLAYERS],
                host_result: None,
            });
        }
        let vote = sync
            .votes
            .iter_mut()
            .find(|vote| vote.instance == instance && vote.kind == *kind)
            .unwrap();
        vote.seats[seat.0 as usize] = true;
        if seat == PlayerId::HOST {
            vote.host_result = Some(result);
        }
        Ok(())
    }

    pub fn announce_modal_instance(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<(), String> {
        {
            let sync = self
                .modal_sync
                .lock()
                .map_err(|_| "modal state lock poisoned")?;
            if sync.required_players <= 1 || sync.announced.contains(&(instance, kind.clone())) {
                return Ok(());
            }
        }
        self.publish_modal_progress(instance, kind)?;
        tracing::info!(
            ?instance,
            ?kind,
            "multiplayer: announced story modal opening"
        );
        self.modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .announced
            .push((instance, kind.clone()));
        Ok(())
    }

    /// Admit host-announced story UI once the client reaches its boundary.
    /// The engine can have crossed that boundary during silent reconstruction;
    /// the host's token, rather than the client's current frame, identifies it.
    pub fn take_ready_story_announcements(&self, frame: u32) -> Result<Vec<ModalKind>, String> {
        // Expiries are host-only, and this is a client admission path; there is
        // nothing to report here.
        self.service_modal_session(false, 0, &mut |_, _, _| {})?;
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        let mut ready = Vec::new();
        let mut retained = Vec::new();
        for progress in std::mem::take(&mut sync.pending_openings) {
            if sync.decisions.iter().any(|decision| {
                decision.instance == progress.instance && decision.kind == progress.kind
            }) {
                continue;
            }
            if progress.instance.opened_frame > frame {
                retained.push(progress);
                continue;
            }
            // The peer's own simulation may already have admitted this
            // occurrence under its skewed frame stamp (H39 mission 28: host
            // frame 1, peer frame 3). The announcement is adopted whole:
            // replace the not-yet-presented local instance with the host's,
            // and rebind any local proposal already cast under the local
            // stamp, or the peer votes for an instance the host never
            // admitted and the barrier wedges. Computed before the mutable
            // find so the guard borrows no state twice.
            let replace_local_stamp = sync
                .occurrences
                .iter()
                .find(|state| state.kind == progress.kind)
                .is_some_and(|state| {
                    progress.instance.occurrence == state.next_occurrence
                        && (state.active.is_some_and(|active| {
                            active != progress.instance
                                && !sync.decisions.iter().any(|decision| {
                                    decision.instance == active && decision.kind == progress.kind
                                })
                        }) || (state.active.is_none()
                            && state.pending.front().is_some_and(|pending| {
                                pending.occurrence == progress.instance.occurrence
                                    && !sync.decisions.iter().any(|decision| {
                                        decision.instance == *pending
                                            && decision.kind == progress.kind
                                    })
                            })))
                });
            if replace_local_stamp {
                let state = sync
                    .occurrences
                    .iter_mut()
                    .find(|state| state.kind == progress.kind)
                    .expect("checked above");
                let local = state.active.or_else(|| state.pending.front().copied());
                if state.active.is_none() {
                    state.pending.pop_front();
                }
                state.active = Some(progress.instance);
                if let Some(local) = local
                    && local != progress.instance
                {
                    for proposal in &mut sync.local_proposals {
                        if proposal.instance == local && proposal.kind == progress.kind {
                            proposal.instance = progress.instance;
                        }
                    }
                }
                ready.push(progress.kind);
                continue;
            }
            match sync
                .occurrences
                .iter_mut()
                .find(|state| state.kind == progress.kind)
            {
                Some(state) if progress.instance.occurrence <= state.next_occurrence => continue,
                Some(state) if state.active.is_some() => {
                    retained.push(progress);
                    continue;
                }
                Some(state) => {
                    state.next_occurrence = progress.instance.occurrence;
                    state.active = Some(progress.instance);
                }
                None => sync.occurrences.push(ModalOccurrenceState {
                    kind: progress.kind.clone(),
                    next_occurrence: progress.instance.occurrence,
                    active: Some(progress.instance),
                    pending: Default::default(),
                }),
            }
            ready.push(progress.kind);
        }
        sync.pending_openings = retained;
        Ok(ready)
    }

    /// The session owns the pause barrier even before a UI surface is drawn.
    /// Control messages continue to be serviced while this holds simulation.
    /// An admitted-but-not-presented occurrence holds the barrier too: on
    /// the peer the simulation admits the story effect before the host
    /// announcement is consumed, and the leave prompt must not take the
    /// modal slot ahead of the queued batch (H39 mission 21).
    pub fn story_barrier_pending(&self) -> bool {
        let sync = self.modal_sync.lock().expect("modal state lock poisoned");
        sync.occurrences.iter().any(|state| {
            is_shared_story_modal(&state.kind)
                && (state.active.is_some_and(|instance| {
                    !sync.decisions.iter().any(|decision| {
                        decision.instance == instance && decision.kind == state.kind
                    })
                }) || (state.active.is_none() && !state.pending.is_empty()))
        })
    }

    pub fn set_modal_player_names(&self, names: Vec<String>) {
        self.modal_sync
            .lock()
            .expect("modal state lock poisoned")
            .player_names = names;
    }

    /// Who still owes an acknowledgement on this page, in the words the page
    /// shows. On the host that is the simulation's seats that have not
    /// answered; a peer names the seats it awaits from the host — never itself,
    /// because it is not the barrier.
    pub fn modal_waiting_names(&self, instance: ModalInstanceId, kind: &ModalKind) -> Vec<String> {
        let sync = self.modal_sync.lock().expect("modal state lock poisoned");
        let vote = sync
            .votes
            .iter()
            .find(|vote| vote.instance == instance && vote.kind == *kind);
        let await_seats = sync.await_seats();
        (0..crate::coop::MAX_PLAYERS as u8)
            .filter(|seat| seat_in_mask(await_seats, PlayerId(*seat)))
            .filter(|seat| !vote.is_some_and(|vote| vote.seats[*seat as usize]))
            .map(|seat| {
                sync.player_names
                    .get(seat as usize)
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Player {}", seat + 1))
            })
            .collect()
    }

    pub fn publish_modal_progress(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<(), String> {
        let sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        let accepted = sync
            .votes
            .iter()
            .find(|vote| vote.instance == instance && vote.kind == *kind)
            .map(|vote| vote.seats)
            .unwrap_or([false; crate::coop::MAX_PLAYERS]);
        self.outgoing
            .try_send(NetOutbound::ModalProgress(ModalProgress {
                instance,
                kind: kind.clone(),
                accepted,
                player_names: sync.player_names.clone(),
            }))
            .map_err(|error| error.to_string())
    }

    pub fn apply_modal_progress(&self, progress: &ModalProgress) -> Result<(), String> {
        self.set_modal_player_names(progress.player_names.clone());
        for (seat, accepted) in progress.accepted.iter().enumerate() {
            if *accepted {
                self.record_modal_vote(
                    progress.instance,
                    &progress.kind,
                    PlayerId(seat as u8),
                    DialogResult::Completed,
                )?;
            }
        }
        Ok(())
    }

    pub fn unanimous_modal_result(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<Option<DialogResult>, String> {
        let sync = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?;
        let await_seats = sync.await_seats();
        Ok(sync
            .votes
            .iter()
            .find(|vote| vote.instance == instance && vote.kind == *kind)
            .filter(|vote| {
                (0..crate::coop::MAX_PLAYERS as u8)
                    .filter(|seat| seat_in_mask(await_seats, PlayerId(*seat)))
                    .all(|seat| vote.seats[seat as usize])
            })
            .and_then(|vote| vote.host_result))
    }

    pub fn record_visible_modal_request(&self, request: VisibleModalRequest) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        // One entry per (seat, instance, kind): the newest result replaces it.
        if let Some(existing) = sync.visible_requests.iter_mut().find(|old| {
            old.from == request.from && old.instance == request.instance && old.kind == request.kind
        }) {
            *existing = request;
            return Ok(());
        }
        // Presentation-only, so a cap evicts instead of erroring: the oldest
        // request of the seat that overflowed, then the globally oldest.
        if sync
            .visible_requests
            .iter()
            .filter(|old| old.from == request.from)
            .count()
            >= MAX_VISIBLE_MODAL_REQUESTS_PER_SEAT
            && let Some(index) = sync
                .visible_requests
                .iter()
                .position(|old| old.from == request.from)
        {
            sync.visible_requests.remove(index);
        }
        if sync.visible_requests.len() >= MAX_VISIBLE_MODAL_REQUESTS {
            sync.visible_requests.pop_front();
        }
        sync.visible_requests.push_back(request);
        Ok(())
    }

    pub fn take_visible_modal_requests(
        &self,
        instance: ModalInstanceId,
        kind: &ModalKind,
    ) -> Result<Vec<VisibleModalRequest>, String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        let mut matched = Vec::new();
        let mut retained = std::collections::VecDeque::new();
        while let Some(request) = sync.visible_requests.pop_front() {
            if request.instance == instance && request.kind == *kind {
                matched.push(request);
            } else {
                retained.push_back(request);
            }
        }
        sync.visible_requests = retained;
        Ok(matched)
    }

    pub fn take_all_visible_modal_requests(&self) -> Result<Vec<VisibleModalRequest>, String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        Ok(sync.visible_requests.drain(..).collect())
    }

    /// Submit a visible client request without changing local modal state.
    /// Channel closure is an authoritative session failure and is propagated.
    pub fn propose_modal_dismiss(
        &self,
        instance: ModalInstanceId,
        kind: ModalKind,
        result: DialogResult,
    ) -> Result<(), String> {
        let proposal = ModalProposal {
            instance,
            kind,
            result,
            requested_frame: self.current_frame(),
        };
        let inserted = {
            let mut sync = self
                .modal_sync
                .lock()
                .map_err(|_| "modal state lock poisoned")?;
            if sync
                .local_proposals
                .iter()
                .any(|old| old.instance == proposal.instance && old.kind == proposal.kind)
            {
                false
            } else {
                if sync.local_proposals.len() >= MAX_LOCAL_MODAL_PROPOSALS {
                    return Err("too many pending modal proposals".to_string());
                }
                // Retained before the send so the cap is exact under concurrent
                // proposers; rolled back if the channel is gone.
                sync.local_proposals.push(proposal.clone());
                true
            }
        };
        if let Err(error) = self
            .outgoing
            .try_send(NetOutbound::ModalProposal(proposal.clone()))
        {
            // Only a proposal this call retained is rolled back: an already
            // retained duplicate must stay for the reconnect resend.
            if inserted {
                self.modal_sync
                    .lock()
                    .map_err(|_| "modal state lock poisoned")?
                    .local_proposals
                    .retain(|old| old.instance != proposal.instance || old.kind != proposal.kind);
            }
            return Err(format!(
                "multiplayer modal proposal channel is closed: {error}"
            ));
        }
        Ok(())
    }

    /// A queued acknowledgement can be lost with its socket. Re-send the exact
    /// retained instance after reconnect, without asking the player to click a
    /// second time. Host vote admission and completed decisions are idempotent.
    pub fn resend_pending_modal_proposals(&self) -> Result<(), String> {
        let proposals = self
            .modal_sync
            .lock()
            .map_err(|_| "modal state lock poisoned")?
            .local_proposals
            .clone();
        for proposal in proposals {
            self.outgoing
                .try_send(NetOutbound::ModalProposal(proposal))
                .map_err(|_| "multiplayer modal proposal channel is closed".to_string())?;
        }
        Ok(())
    }

    /// Publish the host's sole authoritative result for an exact modal.
    /// Channel closure is returned so the caller keeps the modal open instead
    /// of applying a local-only result.
    pub fn decide_modal_dismiss(
        &self,
        instance: ModalInstanceId,
        kind: ModalKind,
        result: DialogResult,
    ) -> Result<(), String> {
        if self.modal_decision(instance, &kind)?.is_some() {
            return Ok(());
        }
        let decision = ModalDecision {
            instance,
            kind,
            result,
            decision_frame: self.current_frame(),
        };
        self.outgoing
            .try_send(NetOutbound::ModalDecision(decision.clone()))
            .map_err(|_| "multiplayer modal decision channel is closed".to_string())?;
        self.retain_modal_decision(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose roster is two players. Both seats are in the session's
    /// simulation: the transport publishes that when the mission releases a
    /// seat into it, and the two fixtures below are the two sides of a session.
    fn fixture() -> (NetChannels, NetEventSender, Receiver<NetOutbound>) {
        let (net, input, output, _, _) = NetChannels::new();
        net.install_session_id(MultiplayerSessionId([7; 32]))
            .unwrap();
        net.set_modal_player_count(2);
        net.session_seats().publish(0b11);
        (net, input, output)
    }

    /// A roster of two players where only the host simulates: seat 1 is
    /// admitted but has not been released into the mission, so it cannot see a
    /// shared page.
    fn host_only_session() -> (NetChannels, NetEventSender, Receiver<NetOutbound>) {
        let (net, input, output, _, _) = NetChannels::new();
        net.install_session_id(MultiplayerSessionId([7; 32]))
            .unwrap();
        net.set_modal_player_count(2);
        net.set_modal_player_names(vec!["Desktop".into(), "Laptop".into()]);
        (net, input, output)
    }

    fn story() -> ModalKind {
        ModalKind::PopupText { text_id: 17 }
    }

    fn forward(output: &Receiver<NetOutbound>, input: &NetEventSender, from: PlayerId) {
        for message in output.try_iter() {
            input
                .send(match message {
                    NetOutbound::ModalProgress(progress) => NetEvent::ModalProgress(progress),
                    NetOutbound::ModalDecision(decision) => NetEvent::ModalDecision(decision),
                    NetOutbound::ModalProposal(proposal) => {
                        NetEvent::ModalProposal { from, proposal }
                    }
                    other => panic!("unexpected session output {other:?}"),
                })
                .unwrap();
        }
    }

    #[test]
    fn modal_ack_budget_expires_into_a_host_decision() {
        let kind = ModalKind::MissionState {
            kind: crate::player_command::MissionStateModalKind::EndState { won: true },
        };
        let (host, _host_in, _host_out) = fixture();
        host.publish_frame(100);
        let instance = host.present_modal(&kind, true).unwrap();
        // The first observation starts the wait.
        host.service_modal_session(true, 1_000, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_wait_remaining_ms(instance, &kind, 1_000),
            Some(MODAL_ACK_BUDGET_MS)
        );
        assert_eq!(
            host.modal_wait_remaining_ms(instance, &kind, 61_000),
            Some(MODAL_ACK_BUDGET_MS - 60_000)
        );
        // The host has decided; the peer has not acknowledged.
        host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
            .unwrap();
        host.service_modal_session(true, 300_999, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(instance, &kind).unwrap(),
            None,
            "the page must still wait before its budget is spent"
        );
        // The decision names the page and the seats that never answered, at
        // the instant the host stops waiting for them.
        let mut expiries = Vec::new();
        host.service_modal_session(true, 301_000, &mut |expired, expired_kind, missing| {
            expiries.push((expired, expired_kind.clone(), missing.to_vec()));
        })
        .unwrap();
        assert_eq!(expiries, vec![(instance, kind.clone(), vec![1])]);
        assert_eq!(
            host.modal_decision(instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "the host continues without the seat that never acknowledged"
        );
        assert_eq!(host.modal_wait_remaining_ms(instance, &kind, 301_000), None);
    }

    /// The #43 capture: a page drawn while a roster seat is still waiting for
    /// its start barrier. That seat cannot see the page, so the page waits for
    /// nobody and completes on the host's own decision.
    #[test]
    fn a_page_awaits_no_seat_that_is_outside_the_simulation() {
        let kind = ModalKind::PopupText { text_id: 17 };
        let (host, _host_in, _host_out) = host_only_session();
        host.publish_frame(0);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let instance = host.present_modal(&kind, true).unwrap();
        host.service_modal_session(true, 1_000, &mut |_, _, _| {})
            .unwrap();
        let waiting = host.modal_waiting_names(instance, &kind);
        assert!(
            !waiting.iter().any(|name| name == "Laptop"),
            "a seat outside the simulation must never be named as awaited: {waiting:?}"
        );
        assert_eq!(
            host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostDecisionQueued,
            "the host's own decision is the whole barrier"
        );
        assert_eq!(
            host.modal_decision(instance, &kind).unwrap(),
            Some(DialogResult::Completed)
        );
        assert_eq!(
            host.modal_waiting_names(instance, &kind),
            Vec::<String>::new(),
            "the decided page awaits nobody"
        );
        assert_eq!(host.modal_wait_remaining_ms(instance, &kind, 1_000), None);
    }

    /// A seat released into the simulation after the page opened takes part:
    /// the barrier is not weakened for the seats that can see the page.
    #[test]
    fn a_seat_released_into_the_simulation_joins_an_open_page() {
        let kind = ModalKind::PopupText { text_id: 17 };
        let (host, host_in, _host_out) = host_only_session();
        host.publish_frame(5);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let instance = host.present_modal(&kind, true).unwrap();
        host.session_seats().publish(0b11);
        assert_eq!(
            host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostVoteQueued,
            "a seat released into the mission before the page closed owes an answer"
        );
        assert_eq!(
            host.modal_waiting_names(instance, &kind),
            ["Laptop"],
            "the page names the seat it now awaits"
        );
        host_in
            .send(NetEvent::ModalProposal {
                from: PlayerId(1),
                proposal: ModalProposal {
                    instance,
                    kind: kind.clone(),
                    result: DialogResult::Completed,
                    requested_frame: 5,
                },
            })
            .unwrap();
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(instance, &kind).unwrap(),
            Some(DialogResult::Completed)
        );
    }

    /// A seat that leaves stops holding the page: the mask shrinks, and the
    /// next service tick decides with the seats that remain.
    #[test]
    fn a_seat_that_leaves_stops_holding_the_page() {
        let kind = ModalKind::PopupText { text_id: 17 };
        let (host, _host_in, _host_out) = fixture();
        host.publish_frame(9);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let instance = host.present_modal(&kind, true).unwrap();
        host.service_modal_session(true, 1_000, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostVoteQueued
        );
        assert_eq!(
            host.modal_wait_remaining_ms(instance, &kind, 1_000),
            Some(MODAL_ACK_BUDGET_MS),
            "a simulating seat's acknowledgement is awaited with a budget"
        );
        host.session_seats().publish(0b1);
        assert_eq!(
            host.modal_waiting_names(instance, &kind),
            Vec::<String>::new(),
            "the departed seat is no longer named"
        );
        host.service_modal_session(true, 2_000, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "the shrink releases the page without spending the budget"
        );
        assert_eq!(host.modal_wait_remaining_ms(instance, &kind, 2_000), None);
    }

    /// The expiry record names only seats the barrier actually counted; a
    /// rostered seat outside the simulation is not blamed for never answering.
    #[test]
    fn expired_ack_names_only_the_seats_in_the_simulation() {
        let kind = ModalKind::MissionState {
            kind: crate::player_command::MissionStateModalKind::EndState { won: true },
        };
        let (host, _host_in, _host_out) = host_only_session();
        host.set_modal_player_count(3);
        host.publish_frame(3);
        // The simulation holds the host and seat 2; seat 1 is admitted but not
        // released into the mission.
        host.session_seats().publish(0b101);
        let instance = host.present_modal(&kind, true).unwrap();
        host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
            .unwrap();
        host.service_modal_session(true, 1_000, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_waiting_names(instance, &kind),
            ["Player 3"],
            "only the simulating seat is named"
        );
        let mut expiries = Vec::new();
        host.service_modal_session(true, 301_000, &mut |expired, expired_kind, missing| {
            expiries.push((expired, expired_kind.clone(), missing.to_vec()));
        })
        .unwrap();
        assert_eq!(expiries, vec![(instance, kind.clone(), vec![2])]);
    }

    #[test]
    #[should_panic(expected = "a session's simulation always contains its host")]
    fn a_mask_without_the_host_is_refused() {
        let (net, _, _, _, _) = NetChannels::new();
        net.session_seats().publish(0b10);
    }

    #[test]
    fn terminal_pages_wait_for_both_players_with_different_presentation_frames() {
        for kind in [
            ModalKind::MissionState {
                kind: crate::player_command::MissionStateModalKind::EndState { won: true },
            },
            ModalKind::FinalDebriefing {
                text_id: crate::player_command::DebriefingTextId::Win { index: 0 },
            },
        ] {
            let (host, host_in, host_out) = fixture();
            let (client, client_in, client_out) = fixture();
            host.publish_frame(100);
            client.publish_frame(87);
            let instance = host.present_modal(&kind, true).unwrap();
            assert_eq!(
                host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
                    .unwrap(),
                ModalPublication::HostVoteQueued
            );
            assert_eq!(host.modal_decision(instance, &kind).unwrap(), None);
            forward(&host_out, &client_in, PlayerId::HOST);
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
            assert!(
                client
                    .take_ready_story_announcements(87)
                    .unwrap()
                    .is_empty()
            );
            assert!(!client.story_barrier_pending());
            let client_instance = client.present_modal(&kind, false).unwrap();
            assert_eq!(instance, client_instance);
            client
                .submit_modal_outcome(instance, &kind, DialogResult::Completed, false)
                .unwrap();
            forward(&client_out, &host_in, PlayerId(1));
            host.service_modal_session(true, 0, &mut |_, _, _| {})
                .unwrap();
            forward(&host_out, &client_in, PlayerId::HOST);
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                host.modal_decision(instance, &kind).unwrap(),
                Some(DialogResult::Completed)
            );
            assert_eq!(
                client.modal_decision(instance, &kind).unwrap(),
                Some(DialogResult::Completed)
            );
        }
    }

    /// H39 mission-28 win-prompt deadlock: LeaveMissionNow is not a
    /// shared story modal, so each seat mints its instance from its
    /// local frame cursor. A peer skewed by one admission frame
    /// proposes under a different `opened_frame` stamp than the host's
    /// admitted instance. Occurrence identity (session, kind,
    /// occurrence) must still converge end-to-end: host decision
    /// published, client completion retires its surface.
    #[test]
    fn leave_prompt_converges_across_admission_frame_skew() {
        let kind = ModalKind::MissionState {
            kind: crate::player_command::MissionStateModalKind::LeaveMissionNow,
        };
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.publish_frame(1);
        let host_instance = host.present_modal(&kind, true).unwrap();
        // LeaveMissionNow requires no acknowledgements: the host decides
        // on its own submit, under its frame-1 instance.
        assert_eq!(
            host.submit_modal_outcome(host_instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostDecisionQueued
        );
        forward(&host_out, &client_in, PlayerId::HOST);
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        // The peer presents one frame late and mints its own stamp.
        client.publish_frame(2);
        let client_instance = client.present_modal(&kind, false).unwrap();
        assert_ne!(
            host_instance, client_instance,
            "skewed admission stamps differ (the live mismatch)"
        );
        assert_eq!(host_instance.occurrence, client_instance.occurrence);
        client
            .submit_modal_outcome(client_instance, &kind, DialogResult::Completed, false)
            .unwrap();
        forward(&client_out, &host_in, PlayerId(1));
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(host_instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "host decision stands under its own instance"
        );
        assert_eq!(
            client.modal_decision(client_instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "client reads the host decision under its minted instance"
        );
        client
            .complete_modal_instance(&kind, client_instance)
            .unwrap();
        assert!(!client.story_barrier_pending());
        assert!(!host.story_barrier_pending());
    }

    /// H39 mission-28 win-prompt deadlock, shared-story form: the host admits
    /// PopupText0 at its frame 1 and announces it; the peer's own simulation
    /// admits the same effect at its skewed frame 3 before the announcement
    /// is consumed. The peer must adopt the host's announced instance whole
    /// (same occurrence, host stamp), so its vote names the instance the
    /// host is waiting on. RED before the fix: adoption skipped the
    /// announcement as already-seen, the peer voted under its local stamp,
    /// and the host hard-errored on a vote that named no admitted instance,
    /// wedging every later frame (H39 `case-H39-e5da5f38fc89` host log ends
    /// on the PopupText0 vote with frames frozen at host 2 / peer 3).
    #[test]
    fn story_announcement_replaces_a_skewed_local_admission() {
        let kind = story();
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        // Host admits and presents at frame 1, votes, and announces.
        host.publish_frame(1);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let host_instance = host.present_modal(&kind, true).unwrap();
        assert_eq!(host_instance.opened_frame, 1);
        assert_eq!(
            host.submit_modal_outcome(host_instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostVoteQueued
        );
        // The peer's simulation admits the same effect at its frame 3.
        client.publish_frame(3);
        client
            .modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let local_instance = client.open_modal_instance(&kind).unwrap();
        assert_eq!(local_instance.opened_frame, 3);
        assert_eq!(local_instance.occurrence, host_instance.occurrence);
        // The announcement arrives; adoption must replace the local stamp.
        forward(&host_out, &client_in, PlayerId::HOST);
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.take_ready_story_announcements(3).unwrap(),
            vec![kind.clone()],
            "the announced story still opens on the peer"
        );
        assert_eq!(
            client.current_modal_instance(&kind).unwrap(),
            host_instance,
            "the peer presents the host's announced instance, not its local stamp"
        );
        // The peer's vote now names the host instance and closes the page.
        client
            .submit_modal_outcome(host_instance, &kind, DialogResult::Completed, false)
            .unwrap();
        forward(&client_out, &host_in, PlayerId(1));
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(host_instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "both votes under one instance decide the page"
        );
    }

    /// H39 mission-21 form: the peer admits the story effect (pending, not
    /// presented) and the host announcement is consumed only if the peer's
    /// local admission used the identical stamp; at a skewed stamp the
    /// pending entry is NOT the host instance, so neither the active
    /// replacement nor the exact-instance adoption fires. The pending entry
    /// must be replaced by the host instance and the barrier must already
    /// report pending from the admission alone, or the peer shows the
    /// leave prompt first and never votes the story page.
    #[test]
    fn story_announcement_replaces_a_pending_skewed_local_admission() {
        let kind = story();
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.publish_frame(0);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let host_instance = host.present_modal(&kind, true).unwrap();
        assert_eq!(
            host.submit_modal_outcome(host_instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostVoteQueued
        );
        // Peer admits at frame 3 but presents nothing yet.
        client.publish_frame(3);
        client
            .modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        assert!(
            client.story_barrier_pending(),
            "the admission alone holds the story barrier"
        );
        forward(&host_out, &client_in, PlayerId::HOST);
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.take_ready_story_announcements(3).unwrap(),
            vec![kind.clone()],
            "the announced story still opens on the peer"
        );
        assert_eq!(
            client.current_modal_instance(&kind).unwrap(),
            host_instance,
            "the peer presents the host's announced instance, not its pending stamp"
        );
        client
            .submit_modal_outcome(host_instance, &kind, DialogResult::Completed, false)
            .unwrap();
        forward(&client_out, &host_in, PlayerId(1));
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(host_instance, &kind).unwrap(),
            Some(DialogResult::Completed)
        );
    }

    /// H39 mission-24 confirmation hang: the peer presented its locally
    /// admitted PopupText0 (opened_frame 3) before any adoption could
    /// replace it, and voted under that stamp. The host's instance is
    /// opened_frame 3 too here, but its occurrence retired earlier: the
    /// proposal names a stamp the host no longer treats as active only
    /// when the host presented under a different stamp (frame 1 vs peer
    /// frame 3). The host must rebind the vote to its active instance for
    /// the same occurrence instead of erroring, or the decision is never
    /// published and the peer's debriefing never opens. RED before the
    /// fix: `service_modal_session` errors and no decision exists.
    #[test]
    fn a_skewed_story_vote_rebinds_to_the_hosts_active_instance() {
        let kind = story();
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        // Host admits and presents at frame 1 and votes.
        host.publish_frame(1);
        host.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let host_instance = host.present_modal(&kind, true).unwrap();
        assert_eq!(
            host.submit_modal_outcome(host_instance, &kind, DialogResult::Completed, true)
                .unwrap(),
            ModalPublication::HostVoteQueued
        );
        // Peer admits at frame 3 and presents its own stamp (no adoption
        // runs before its vote, as in the live hang).
        client.publish_frame(3);
        client
            .modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let local_instance = client.present_modal(&kind, false).unwrap();
        assert_ne!(local_instance, host_instance);
        assert_eq!(local_instance.occurrence, host_instance.occurrence);
        client
            .submit_modal_outcome(local_instance, &kind, DialogResult::Completed, false)
            .unwrap();
        forward(&client_out, &host_in, PlayerId(1));
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            host.modal_decision(host_instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "the rebound vote completes the barrier under the host instance"
        );
        forward(&host_out, &client_in, PlayerId::HOST);
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.modal_decision(local_instance, &kind).unwrap(),
            Some(DialogResult::Completed),
            "the deciding seat's instance clears the peer's local surface"
        );
    }

    #[test]
    fn terminal_client_requests_acknowledge_without_overriding_host_choice() {
        let kind = ModalKind::FinalDebriefing {
            text_id: crate::player_command::DebriefingTextId::Win { index: 0 },
        };
        for requested in [DialogResult::Restart, DialogResult::Load { slot: 7 }] {
            let (host, host_in, _host_out) = fixture();
            let (client, _, client_out) = fixture();
            let instance = host.present_modal(&kind, true).unwrap();
            client.present_modal(&kind, false).unwrap();
            host.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
                .unwrap();
            client
                .submit_modal_outcome(instance, &kind, requested, false)
                .unwrap();
            forward(&client_out, &host_in, PlayerId(1));
            host.service_modal_session(true, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                host.modal_decision(instance, &kind).unwrap(),
                Some(DialogResult::Completed)
            );

            let (host, _host_in, _host_out) = fixture();
            let instance = host.present_modal(&kind, true).unwrap();
            assert_eq!(
                host.submit_modal_outcome(instance, &kind, requested, true)
                    .unwrap(),
                ModalPublication::HostDecisionQueued
            );
            assert_eq!(
                host.modal_decision(instance, &kind).unwrap(),
                Some(requested)
            );
        }
    }

    #[test]
    fn effect_identity_precedes_rendering_and_repeated_kinds_remain_distinct() {
        let (host, _, _) = fixture();
        host.publish_frame(12);
        host.modal_effect_admission()
            .admit(&[story(), story()])
            .unwrap();
        host.publish_frame(90);
        let first = host.open_modal_instance(&story()).unwrap();
        assert_eq!(first.opened_frame, 12);
        assert_eq!(host.open_modal_instance(&story()).unwrap(), first);
        host.complete_modal_instance(&story(), first).unwrap();
        let second = host.open_modal_instance(&story()).unwrap();
        assert_eq!(second.opened_frame, 12);
        assert_eq!(second.occurrence, first.occurrence + 1);
        host.complete_modal_instance(&story(), second).unwrap();
        assert!(
            host.open_modal_instance(&story()).is_err(),
            "widgets cannot invent story events"
        );
    }

    #[test]
    fn delayed_client_and_consecutive_scrolls_complete_without_widget_polling() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.modal_effect_admission()
            .admit(&[story(), story()])
            .unwrap();
        for expected_occurrence in 1..=2 {
            let instance = host.present_modal(&story(), true).unwrap();
            assert_eq!(instance.occurrence, expected_occurrence);
            host.record_modal_vote(instance, &story(), PlayerId::HOST, DialogResult::Completed)
                .unwrap();
            host.publish_modal_progress(instance, &story()).unwrap();
            // Loading or a suspended process delays all delivery. The simulation
            // stays frozen; the session still processes its control messages.
            forward(&host_out, &client_in, PlayerId::HOST);
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                client.take_ready_story_announcements(0).unwrap(),
                vec![story()]
            );
            assert!(client.take_ready_story_announcements(0).unwrap().is_empty());
            assert_eq!(client.current_modal_instance(&story()).unwrap(), instance);
            assert!(
                client.story_barrier_pending(),
                "session holds before a widget exists"
            );
            client
                .propose_modal_dismiss(instance, story(), DialogResult::Completed)
                .unwrap();
            // Repeated delivery must not cause a second decision or next scroll.
            client
                .propose_modal_dismiss(instance, story(), DialogResult::Completed)
                .unwrap();
            forward(&client_out, &host_in, PlayerId(1));
            host.service_modal_session(true, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                host.modal_decision(instance, &story()).unwrap(),
                Some(DialogResult::Completed)
            );
            forward(&host_out, &client_in, PlayerId::HOST);
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                client.modal_decision(instance, &story()).unwrap(),
                Some(DialogResult::Completed)
            );
            assert!(!host.story_barrier_pending());
            assert!(!client.story_barrier_pending());
            host.complete_modal_instance(&story(), instance).unwrap();
            client.complete_modal_instance(&story(), instance).unwrap();
        }
        assert_eq!(host.current_frame(), 0);
        assert_eq!(client.current_frame(), 0);
        assert!(host_out.try_recv().is_err());
    }

    #[test]
    fn reconnect_recovers_opening_and_dismissal_without_reopening_completed_scroll() {
        let (host, _, output) = fixture();
        host.modal_effect_admission()
            .admit(&[story(), story()])
            .unwrap();
        let first = host.present_modal(&story(), true).unwrap();
        let NetOutbound::ModalProgress(opening) = output.try_recv().unwrap() else {
            panic!("opening");
        };
        let mut recovery = ModalRecoveryState::default();
        recovery.observe_progress(opening.clone());
        // A newly created client never saw the original one-shot announcement.
        let (client, client_in, _) = fixture();
        for msg in recovery.messages() {
            let NetMsg::ModalProgress(progress) = msg else {
                panic!("active progress");
            };
            client_in.send(NetEvent::ModalProgress(progress)).unwrap();
        }
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.take_ready_story_announcements(0).unwrap(),
            vec![story()]
        );
        host.decide_modal_dismiss(first, story(), DialogResult::Completed)
            .unwrap();
        let NetOutbound::ModalDecision(close) = output.try_recv().unwrap() else {
            panic!("decision");
        };
        recovery.observe_decision(close);
        host.complete_modal_instance(&story(), first).unwrap();
        let second = host.present_modal(&story(), true).unwrap();
        let NetOutbound::ModalProgress(next) = output.try_recv().unwrap() else {
            panic!("next opening");
        };
        recovery.observe_progress(next);
        recovery.observe_progress(opening); // late duplicate cannot resurrect it
        for msg in recovery.messages() {
            client_in
                .send(match msg {
                    NetMsg::ModalDecision(decision) => NetEvent::ModalDecision(decision),
                    NetMsg::ModalProgress(progress) => NetEvent::ModalProgress(progress),
                    _ => unreachable!(),
                })
                .unwrap();
        }
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.modal_decision(first, &story()).unwrap(),
            Some(DialogResult::Completed)
        );
        client.complete_modal_instance(&story(), first).unwrap();
        assert_eq!(
            client.take_ready_story_announcements(0).unwrap(),
            vec![story()]
        );
        assert_eq!(client.current_modal_instance(&story()).unwrap(), second);
        assert!(client.take_ready_story_announcements(0).unwrap().is_empty());
    }

    #[test]
    fn rollback_preserves_acknowledged_occurrences_and_recovers_new_effects_once() {
        let (host, _input, _output) = fixture();
        host.publish_frame(12);
        let admission = host.modal_effect_admission();
        admission.admit(&[story()]).unwrap();
        let first = host.present_modal(&story(), true).unwrap();
        host.decide_modal_dismiss(first, story(), DialogResult::Completed)
            .unwrap();
        host.complete_modal_instance(&story(), first).unwrap();
        host.publish_frame(30);
        assert!(
            admission
                .reconcile_frames(12, 13, &[(12, [story()].to_vec())])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            admission
                .reconcile_frames(12, 13, &[(12, [story(), story()].to_vec())])
                .unwrap(),
            vec![story()]
        );
        assert!(
            admission
                .reconcile_frames(12, 13, &[(12, [story(), story()].to_vec())])
                .unwrap()
                .is_empty()
        );
        let recovered = host.present_modal(&story(), true).unwrap();
        assert_eq!(recovered.opened_frame, 12);
        assert_eq!(recovered.occurrence, first.occurrence + 1);
        assert_eq!(
            host.modal_decision(first, &story()).unwrap(),
            Some(DialogResult::Completed)
        );
        assert_eq!(host.modal_decision(recovered, &story()).unwrap(), None);
    }

    #[test]
    fn discarding_a_batch_does_not_reuse_its_identity_for_a_later_batch() {
        let (host, _input, _output) = fixture();
        host.modal_effect_admission()
            .admit(&[story(), story(), story()])
            .unwrap();
        let first = host.present_modal(&story(), true).unwrap();
        host.decide_modal_dismiss(first, story(), DialogResult::Aborted)
            .unwrap();
        host.complete_modal_instance(&story(), first).unwrap();
        host.discard_pending_modal(&story()).unwrap();
        let future = host.present_modal(&story(), true).unwrap();
        assert_eq!(future.occurrence, 3);
        host.complete_modal_instance(&story(), first).unwrap();
        assert_eq!(host.current_modal_instance(&story()).unwrap(), future);
    }

    #[test]
    fn reconnect_retransmits_a_lost_acknowledgement_until_a_decision_is_received() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.modal_effect_admission().admit(&[story()]).unwrap();
        let instance = host.present_modal(&story(), true).unwrap();
        host.record_modal_vote(instance, &story(), PlayerId::HOST, DialogResult::Completed)
            .unwrap();
        forward(&host_out, &client_in, PlayerId::HOST);
        assert_eq!(
            client.take_ready_story_announcements(0).unwrap(),
            vec![story()]
        );
        client
            .propose_modal_dismiss(instance, story(), DialogResult::Completed)
            .unwrap();
        let lost = client_out.try_recv().unwrap();
        assert!(matches!(lost, NetOutbound::ModalProposal(_)));
        assert!(host.story_barrier_pending());
        client.resend_pending_modal_proposals().unwrap();
        forward(&client_out, &host_in, PlayerId(1));
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        forward(&host_out, &client_in, PlayerId::HOST);
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert!(!host.story_barrier_pending());
        assert!(!client.story_barrier_pending());
        client.resend_pending_modal_proposals().unwrap();
        assert!(
            client_out.try_recv().is_err(),
            "resolved acknowledgements must not be retried"
        );
    }

    #[test]
    fn rollback_moving_a_story_to_another_tick_does_not_open_it_twice() {
        let (host, _input, _output) = fixture();
        host.publish_frame(18);
        let admission = host.modal_effect_admission();
        admission.admit(&[story()]).unwrap();
        let instance = host.present_modal(&story(), true).unwrap();
        host.decide_modal_dismiss(instance, story(), DialogResult::Completed)
            .unwrap();
        host.complete_modal_instance(&story(), instance).unwrap();
        assert!(
            admission
                .reconcile_frames(10, 30, &[(12, vec![story()])])
                .unwrap()
                .is_empty()
        );
        assert!(
            admission
                .reconcile_frames(10, 30, &[(25, vec![story()])])
                .unwrap()
                .is_empty()
        );
        assert!(
            admission
                .reconcile_frames(20, 30, &[(24, vec![story()])])
                .unwrap()
                .is_empty(),
            "subsequent rollback uses the corrected event position"
        );
        assert_eq!(
            admission
                .reconcile_frames(10, 30, &[(12, vec![story()]), (25, vec![story()])])
                .unwrap(),
            vec![story()]
        );
        let additional = host.present_modal(&story(), true).unwrap();
        assert_eq!(additional.opened_frame, 25);
        assert_eq!(additional.occurrence, instance.occurrence + 1);
    }

    #[test]
    fn early_decision_is_retained_and_conflicting_decisions_are_rejected() {
        let (client, incoming, _) = fixture();
        let decision = ModalDecision {
            instance: ModalInstanceId {
                session_id: client.session_id().unwrap(),
                opened_frame: 0,
                occurrence: 1,
            },
            kind: story(),
            result: DialogResult::Completed,
            decision_frame: 1,
        };
        incoming
            .send(NetEvent::ModalDecision(decision.clone()))
            .unwrap();
        incoming
            .send(NetEvent::ModalDecision(decision.clone()))
            .unwrap();
        client
            .service_modal_session(false, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(
            client.modal_decision(decision.instance, &story()).unwrap(),
            Some(DialogResult::Completed)
        );
        incoming
            .send(NetEvent::ModalDecision(ModalDecision {
                result: DialogResult::Aborted,
                ..decision
            }))
            .unwrap();
        assert!(
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap_err()
                .contains("conflicting")
        );
    }

    fn visible(from: u8, occurrence: u64, text_id: i32) -> VisibleModalRequest {
        VisibleModalRequest {
            from: PlayerId(from),
            instance: ModalInstanceId {
                session_id: MultiplayerSessionId([7; 32]),
                opened_frame: 0,
                occurrence,
            },
            kind: ModalKind::PopupText { text_id },
            result: DialogResult::Completed,
            requested_frame: 0,
        }
    }

    fn progress(session_id: MultiplayerSessionId, occurrence: u64, text_id: i32) -> ModalProgress {
        ModalProgress {
            instance: ModalInstanceId {
                session_id,
                opened_frame: 0,
                occurrence,
            },
            kind: ModalKind::PopupText { text_id },
            accepted: [false; crate::coop::MAX_PLAYERS],
            player_names: Vec::new(),
        }
    }

    #[test]
    fn visible_modal_requests_dedupe_by_seat_and_instance() {
        let (host, _input, _output) = fixture();
        host.record_visible_modal_request(visible(1, 1, 7)).unwrap();
        let mut newer = visible(1, 1, 7);
        newer.result = DialogResult::Aborted;
        host.record_visible_modal_request(newer).unwrap();
        let sync = host.modal_sync.lock().unwrap();
        assert_eq!(sync.visible_requests.len(), 1);
        assert_eq!(sync.visible_requests[0].result, DialogResult::Aborted);
    }

    #[test]
    fn visible_modal_requests_evict_the_oldest_of_one_seat() {
        let (host, _input, _output) = fixture();
        for text_id in 0..=MAX_VISIBLE_MODAL_REQUESTS_PER_SEAT as i32 {
            host.record_visible_modal_request(visible(1, text_id as u64, text_id))
                .unwrap();
        }
        let sync = host.modal_sync.lock().unwrap();
        assert_eq!(
            sync.visible_requests.len(),
            MAX_VISIBLE_MODAL_REQUESTS_PER_SEAT
        );
        assert!(
            !sync
                .visible_requests
                .iter()
                .any(|request| request.kind == ModalKind::PopupText { text_id: 0 })
        );
    }

    #[test]
    fn modal_inbox_stops_at_capacity_and_leaves_transport_events() {
        let (host, input, _output) = fixture();
        let session_id = host.session_id().unwrap();
        for occurrence in 0..MAX_MODAL_INBOX as u64 {
            host.defer_modal_event(NetEvent::ModalProgress(progress(session_id, occurrence, 0)))
                .unwrap();
        }
        input
            .send(NetEvent::ModalProgress(progress(session_id, 99, 0)))
            .unwrap();
        host.service_modal_session(true, 0, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(host.modal_sync.lock().unwrap().inbox.len(), MAX_MODAL_INBOX);
        for _ in 0..MAX_MODAL_INBOX {
            host.try_recv_modal_event().unwrap();
        }
        assert!(matches!(
            host.try_recv_modal_event().unwrap(),
            NetEvent::ModalProgress(progress) if progress.instance.occurrence == 99
        ));
    }

    #[test]
    fn pending_modal_openings_are_deduped_and_capped() {
        let (client, input, _output) = fixture();
        let session_id = client.session_id().unwrap();
        for text_id in 0..=MAX_PENDING_MODAL_OPENINGS as i32 {
            input
                .send(NetEvent::ModalProgress(progress(
                    session_id,
                    text_id as u64 + 1,
                    text_id,
                )))
                .unwrap();
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
        }
        let sync = client.modal_sync.lock().unwrap();
        assert_eq!(sync.pending_openings.len(), MAX_PENDING_MODAL_OPENINGS);
        assert!(
            !sync
                .pending_openings
                .iter()
                .any(|opening| opening.kind == ModalKind::PopupText { text_id: 0 })
        );
    }

    #[test]
    fn local_modal_proposals_are_capped_per_instance() {
        let (client, _input, _output) = fixture();
        let session_id = client.session_id().unwrap();
        let instance = |occurrence: u64| ModalInstanceId {
            session_id,
            opened_frame: 0,
            occurrence,
        };
        for text_id in 0..MAX_LOCAL_MODAL_PROPOSALS as i32 {
            client
                .propose_modal_dismiss(
                    instance(text_id as u64 + 1),
                    ModalKind::PopupText { text_id },
                    DialogResult::Completed,
                )
                .unwrap();
        }
        assert_eq!(
            client
                .propose_modal_dismiss(
                    instance(MAX_LOCAL_MODAL_PROPOSALS as u64 + 1),
                    ModalKind::PopupText {
                        text_id: MAX_LOCAL_MODAL_PROPOSALS as i32
                    },
                    DialogResult::Completed,
                )
                .unwrap_err(),
            "too many pending modal proposals"
        );
        // A duplicate of a retained proposal is still accepted and adds none.
        client
            .propose_modal_dismiss(
                instance(1),
                ModalKind::PopupText { text_id: 0 },
                DialogResult::Completed,
            )
            .unwrap();
        assert_eq!(
            client.modal_sync.lock().unwrap().local_proposals.len(),
            MAX_LOCAL_MODAL_PROPOSALS
        );
    }

    #[test]
    fn failed_proposal_resend_keeps_the_retained_proposal() {
        let (client, _input, output) = fixture();
        let instance = ModalInstanceId {
            session_id: client.session_id().unwrap(),
            opened_frame: 0,
            occurrence: 1,
        };
        let kind = story();
        client
            .propose_modal_dismiss(instance, kind.clone(), DialogResult::Completed)
            .unwrap();
        drop(output);
        assert!(
            client
                .propose_modal_dismiss(instance, kind, DialogResult::Completed)
                .is_err()
        );
        assert_eq!(
            client.modal_sync.lock().unwrap().local_proposals.len(),
            1,
            "a failed duplicate send must not drop the entry the reconnect resend owns"
        );
    }
}
