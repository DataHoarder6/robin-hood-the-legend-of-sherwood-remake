use robin_engine::multiplayer as engine_multiplayer;
use robin_engine::player_command::{DialogResult, ModalKind, PlayerId};
use serde::{Deserialize, Serialize};

use crate::observability::EventKind;

pub use engine_multiplayer::ModalPublication;

/// Surface a modal session failure through the same fatal path a transport
/// `Fatal` takes: the event lands in the deferred queue the mission drain
/// reads first, where it becomes a `SessionProtocolFailure::TransportFatal`
/// mission error. The modal surface stays open until that drain ends the
/// mission, so a genuine session error (conflicting decision, wrong-session
/// progress, poisoned lock) fails the session instead of crashing the
/// process or silently wedging the batch. Duplicate reports of the same
/// failure are queued once.
pub(crate) fn enqueue_modal_fatal(net: &engine_multiplayer::NetChannels, message: String) {
    let already_queued = net
        .deferred_events
        .lock()
        .map(|queue| {
            queue.iter().any(|event| {
                matches!(event, engine_multiplayer::NetEvent::Fatal(fatal) if fatal.to_string() == message)
            })
        })
        .unwrap_or(false);
    if already_queued {
        return;
    }
    tracing::error!(%message, "modal session failure; queuing fatal multiplayer session error");
    net.defer_events(vec![engine_multiplayer::NetEvent::Fatal(
        engine_multiplayer::NetFatal::new(std::io::Error::new(std::io::ErrorKind::Other, message)),
    )]);
}

/// Retire one occurrence whose widget will never exist (filtered builder
/// item, or resources vanished mid-batch). A client proposes `Completed`
/// and retires locally; a host decides/discards per the session layer. A
/// failure here is a genuine session error, so it is logged and queued as
/// fatal (see [`enqueue_modal_fatal`]) instead of panicking in UI code.
pub(crate) fn retire_unrenderable_modal(
    net: &engine_multiplayer::NetChannels,
    kind: &ModalKind,
    is_host: bool,
) -> Option<engine_multiplayer::ModalInstanceId> {
    match net.auto_complete_unrenderable_modal(kind, is_host) {
        Ok(instance) => instance,
        Err(error) => {
            enqueue_modal_fatal(
                net,
                format!("modal auto-completion failed for {kind:?}: {error}"),
            );
            None
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
enum DismissalState {
    #[default]
    Open,
    Pending {
        result: DialogResult,
    },
    AwaitingAuthority,
    Complete,
}

/// Shared driver policy: a local outcome is retained until publication succeeds.
/// Failed sends retry on subsequent UI ticks, without accepting another outcome
/// or confusing the failure with a successfully submitted client proposal.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ModalDismissalGate {
    state: DismissalState,
    network: Option<(engine_multiplayer::ModalInstanceId, ModalKind)>,
    last_error: Option<String>,
}

impl ModalDismissalGate {
    /// Retire retry state when the owning driver applies an already-authoritative
    /// replay/remote decision or discards the screen. Emits no local decision.
    pub(crate) fn retire(&mut self) {
        self.state = DismissalState::Complete;
        self.network = None;
        self.last_error = None;
    }

    pub(crate) fn is_pending(&self) -> bool {
        matches!(
            self.state,
            DismissalState::Pending { .. } | DismissalState::AwaitingAuthority
        )
    }

    pub(crate) fn request(
        &mut self,
        result: DialogResult,
        net: Option<&ModalNet<'_>>,
    ) -> Option<DialogResult> {
        if !matches!(self.state, DismissalState::Open) {
            // Every production caller guards with `is_pending` and drops the
            // screen/gate once a request completes, so a repeat request here
            // means the state advanced underneath the caller (a repeated UI
            // tick after completion, or a second dismissal input in one
            // frame). The gate's contract is to retain the first outcome
            // without accepting another, so ignore the repeat (logged once
            // via `record_error`) and retry delivery of the retained
            // outcome instead of panicking per-frame UI code.
            self.record_error(
                "modal dismissal requested again after a local outcome was already recorded; ignoring repeat request"
                    .to_owned(),
            );
            return self.poll(net);
        }
        self.network = net.map(|net| (net.instance, net.kind.clone()));
        self.state = DismissalState::Pending { result };
        self.poll(net)
    }

    pub(crate) fn poll(&mut self, net: Option<&ModalNet<'_>>) -> Option<DialogResult> {
        if matches!(self.state, DismissalState::Complete) {
            return None;
        }
        if let Some((instance, kind)) = &self.network
            && let Some(net) = net
            && (net.instance != *instance || net.kind != *kind)
        {
            self.record_error(
                "multiplayer modal identity changed before its pending decision completed"
                    .to_owned(),
            );
            return None;
        }
        if let Some(result) = net.and_then(ModalNet::poll_remote_dismissal) {
            self.state = DismissalState::Complete;
            return Some(result);
        }
        let DismissalState::Pending { result } = &self.state else {
            return None;
        };
        let publication = match net {
            Some(net) => net.publish(*result),
            None if self.network.is_none() => {
                let result = *result;
                self.state = DismissalState::Complete;
                return Some(result);
            }
            None => Err("multiplayer transport disappeared before modal publication".to_owned()),
        };
        match publication {
            Ok(ModalPublication::HostDecisionQueued) => {
                let result = *result;
                self.state = DismissalState::Complete;
                Some(result)
            }
            Ok(ModalPublication::ClientProposalQueued | ModalPublication::HostVoteQueued) => {
                self.state = DismissalState::AwaitingAuthority;
                None
            }
            Err(error) => {
                self.record_error(error);
                None
            }
        }
    }

    fn record_error(&mut self, error: String) {
        if self.last_error.as_ref() != Some(&error) {
            tracing::error!(%error, "modal publication failed; retaining outcome for next UI tick retry");
            self.last_error = Some(error);
        }
    }
}

/// Multiplayer synchronization hook for cooperative modal UI.
///
/// Each modal occurrence is identified by the host session, the frame on which
/// its effect was admitted, and a per-kind occurrence counter. Clients can submit visible
/// requests, but only a host-authored decision may close the surface.
pub struct ModalNet<'a> {
    net: &'a engine_multiplayer::NetChannels,
    kind: ModalKind,
    instance: engine_multiplayer::ModalInstanceId,
    is_host: bool,
}

impl<'a> ModalNet<'a> {
    /// Bind a surface to its admitted occurrence, reporting a binding
    /// failure instead of panicking in per-frame UI code.
    pub fn try_new(
        net: &'a engine_multiplayer::NetChannels,
        kind: ModalKind,
        is_host: bool,
    ) -> Result<Self, String> {
        let instance = if engine_multiplayer::is_shared_story_modal(&kind) {
            net.current_modal_instance(&kind)
        } else {
            net.open_modal_instance(&kind)
        }?;
        Ok(Self {
            net,
            kind,
            instance,
            is_host,
        })
    }

    pub fn new(net: &'a engine_multiplayer::NetChannels, kind: ModalKind, is_host: bool) -> Self {
        match Self::try_new(net, kind.clone(), is_host) {
            Ok(modal) => modal,
            Err(error) => {
                // The surface cannot be bound, so it can never proceed: queue
                // the failure as a fatal session error for the mission drain
                // (the transport-Fatal path) and bind a placeholder identity
                // that no real occurrence can match. The placeholder is never
                // usable — publication/polling against it only re-reports the
                // fatal — but constructing it keeps this per-frame constructor
                // panic-free for callers that bind on every tick.
                enqueue_modal_fatal(
                    net,
                    format!("failed to bind multiplayer modal {kind:?}: {error}"),
                );
                let session_id = net
                    .session_id()
                    .unwrap_or(engine_multiplayer::MultiplayerSessionId([0; 32]));
                Self {
                    net,
                    kind,
                    instance: engine_multiplayer::ModalInstanceId {
                        session_id,
                        opened_frame: net.current_frame(),
                        occurrence: 0,
                    },
                    is_host,
                }
            }
        }
    }

    pub fn reborrow(&self) -> ModalNet<'_> {
        ModalNet {
            net: self.net,
            kind: self.kind.clone(),
            instance: self.instance,
            is_host: self.is_host,
        }
    }

    pub fn instance(&self) -> engine_multiplayer::ModalInstanceId {
        self.instance
    }

    pub fn is_authority(&self) -> bool {
        self.is_host
    }

    pub fn waiting_message(&self) -> String {
        let names = self.net.modal_waiting_names(self.instance, &self.kind);
        if names.is_empty() {
            return "Waiting for the host to continue...".into();
        }
        let remaining = self.net.modal_wait_remaining_ms(
            self.instance,
            &self.kind,
            u64::from(crate::window::process_uptime_ms()),
        );
        match remaining {
            Some(remaining_ms) => format!(
                "Waiting for {} (continuing without them in {} s)...",
                names.join(", "),
                remaining_ms.div_ceil(1000)
            ),
            None => format!("Waiting for {}...", names.join(", ")),
        }
    }

    pub fn publish(&self, result: DialogResult) -> Result<ModalPublication, String> {
        let publication =
            self.net
                .submit_modal_outcome(self.instance, &self.kind, result, self.is_host)?;
        match publication {
            ModalPublication::HostDecisionQueued => {
                self.net
                    .complete_modal_instance(&self.kind, self.instance)?;
                self.record(EventKind::ModalAcked, "modal decided (host authority)")
                    .field("result", format!("{result:?}"))
                    .record();
            }
            ModalPublication::ClientProposalQueued => {
                self.record(EventKind::ModalProposed, "modal outcome proposed to host")
                    .field("result", format!("{result:?}"))
                    .record();
            }
            ModalPublication::HostVoteQueued => {
                self.record(
                    EventKind::ModalProposed,
                    "host vote recorded; peers still owe an acknowledgement",
                )
                .field("result", format!("{result:?}"))
                .record();
            }
        }
        Ok(publication)
    }

    pub fn poll_remote_dismissal(&self) -> Option<DialogResult> {
        // A genuine session error (conflicting client decision, wrong-session
        // progress, poisoned lock) must not panic per-frame UI code. Queue it
        // as a fatal session error for the mission drain — the same path a
        // transport Fatal takes — and keep the surface open until that drain
        // ends the mission. The offending event was consumed by the failed
        // service, so merely retrying here could wait forever for a decision
        // that will never be retained; the fatal is what prevents the wedge.
        if let Err(error) = self.net.service_modal_session(
            self.is_host,
            u64::from(crate::window::process_uptime_ms()),
            // The session records an expiry where it is decided; a surface
            // that happens to be polling must not own that fact.
            &mut crate::game_session::record_modal_expiry,
        ) {
            enqueue_modal_fatal(
                self.net,
                format!(
                    "modal session control failed for {:?} {:?}: {error}",
                    self.kind, self.instance
                ),
            );
            return None;
        }
        let result = match self.net.modal_decision(self.instance, &self.kind) {
            Ok(result) => result,
            Err(error) => {
                enqueue_modal_fatal(
                    self.net,
                    format!(
                        "modal session decision read failed for {:?} {:?}: {error}",
                        self.kind, self.instance
                    ),
                );
                return None;
            }
        };
        if let Some(result) = result {
            if let Err(error) = self.net.complete_modal_instance(&self.kind, self.instance) {
                // The authoritative decision is already applied locally; the
                // retirement failure is still a session error worth failing
                // on, but it must not lose the decision or crash the UI.
                enqueue_modal_fatal(
                    self.net,
                    format!(
                        "failed to retire modal projection for {:?} {:?}: {error}",
                        self.kind, self.instance
                    ),
                );
            }
            self.record(
                EventKind::ModalAcked,
                "modal decision applied from the authoritative host",
            )
            .field("result", format!("{result:?}"))
            .record();
        }
        result
    }

    /// Whether a fatal session error is already queued for the mission
    /// drain. This peeks at the same deferred queue
    /// [`enqueue_modal_fatal`] pushes to (and the drain reads first via
    /// `try_recv_event`) without consuming anything: legacy blocking
    /// modal loops, which never return to the frame loop that drains,
    /// poll this each iteration so a mid-block service error exits the
    /// block and lets that drain surface the fatal. A poisoned queue
    /// panics here exactly as in `defer_events`/`try_recv_event` rather
    /// than being mistaken for "no fatal".
    pub(crate) fn has_queued_fatal(&self) -> bool {
        self.net
            .deferred_events
            .lock()
            .expect("multiplayer deferred event queue poisoned")
            .iter()
            .any(|event| matches!(event, engine_multiplayer::NetEvent::Fatal(_)))
    }

    /// One session event for this modal occurrence: every modal hook names the
    /// instance it acted on, so a reader never has to infer which page a line
    /// belongs to. The seat stays blank: this adapter binds a surface, not a
    /// participant, and the role names which side decided.
    fn record(&self, kind: EventKind, message: &str) -> crate::observability::Event {
        crate::observability::event(kind, message.to_owned())
            .field("instance", self.instance)
            .field("modal", format!("{:?}", self.kind))
            .field("role", if self.is_host { "host" } else { "peer" })
    }

    /// Drain acknowledgements for presentation. Story pages still require
    /// every participant, including the host, before publishing a decision.
    pub fn take_visible_requests(&self) -> Vec<(PlayerId, DialogResult)> {
        match self
            .net
            .take_visible_modal_requests(self.instance, &self.kind)
        {
            Ok(requests) => requests
                .into_iter()
                .map(|request| (request.from, request.result))
                .collect(),
            Err(error) => {
                // No requests can be shown until the session is repaired;
                // queue the failure as fatal (the transport-Fatal path)
                // instead of panicking the widget that asked.
                enqueue_modal_fatal(
                    self.net,
                    format!(
                        "failed to read visible multiplayer modal requests for {:?} {:?}: {error}",
                        self.kind, self.instance
                    ),
                );
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robin_engine::multiplayer::{NetChannels, NetEvent, NetOutbound};

    fn bind_modal(net: &NetChannels, kind: ModalKind, is_host: bool) -> ModalNet<'_> {
        // Most adapter fixtures start at an already-admitted effect boundary.
        // Tests covering transport admission use the real host announcement.
        if net.open_modal_instance(&kind).is_err() {
            net.modal_effect_admission()
                .admit(std::slice::from_ref(&kind))
                .unwrap();
        }
        net.present_modal(&kind, is_host).unwrap();
        ModalNet::new(net, kind, is_host)
    }

    fn kind() -> ModalKind {
        ModalKind::PopupText { text_id: 7 }
    }

    fn fixture() -> (
        NetChannels,
        std::sync::mpsc::Sender<NetEvent>,
        std::sync::mpsc::Receiver<NetOutbound>,
    ) {
        let (net, incoming, outgoing, _cursor, _snapshot) = NetChannels::new();
        net.install_session_id(engine_multiplayer::MultiplayerSessionId([4; 32]))
            .unwrap();
        (net, incoming, outgoing)
    }

    #[test]
    fn client_proposal_does_not_become_a_decision_locally() {
        let (net, _incoming, outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        assert_eq!(
            modal.publish(DialogResult::Completed).unwrap(),
            ModalPublication::ClientProposalQueued
        );
        assert!(matches!(
            outgoing.try_recv().expect("proposal"),
            NetOutbound::ModalProposal(engine_multiplayer::ModalProposal { instance, kind: observed, result: DialogResult::Completed, requested_frame: 0 })
                if instance == modal.instance() && observed == kind()
        ));
        assert!(modal.poll_remote_dismissal().is_none());
    }

    #[test]
    fn host_proposal_is_advisory_until_host_ui_decides() {
        let (net, incoming, outgoing) = fixture();
        net.set_modal_player_count(2);
        net.session_seats().publish(0b11);
        let modal = bind_modal(&net, kind(), true);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProgress(_)
        ));
        incoming
            .send(NetEvent::ModalProposal {
                from: PlayerId(1),
                proposal: engine_multiplayer::ModalProposal {
                    instance: modal.instance(),
                    kind: kind(),
                    result: DialogResult::Aborted,
                    requested_frame: 0,
                },
            })
            .unwrap();
        assert_eq!(modal.poll_remote_dismissal(), None);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProgress(_)
        ));
        assert_eq!(
            modal.take_visible_requests(),
            vec![(PlayerId(1), DialogResult::Aborted)]
        );

        assert_eq!(
            modal.publish(DialogResult::Completed).unwrap(),
            ModalPublication::HostDecisionQueued
        );
        assert!(matches!(
            outgoing.try_recv().expect("decision"),
            NetOutbound::ModalDecision(engine_multiplayer::ModalDecision { kind: observed, result: DialogResult::Completed, .. })
                if observed == kind()
        ));
    }

    #[test]
    fn host_waits_for_every_client_including_late_loading_clients() {
        let (net, incoming, outgoing) = fixture();
        net.set_modal_player_count(3);
        net.session_seats().publish(0b111);
        let modal = bind_modal(&net, kind(), true);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProgress(_)
        ));
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Completed, Some(&modal)), None);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProgress(_)
        ));
        for seat in [1, 1, 2] {
            incoming
                .send(NetEvent::ModalProposal {
                    from: PlayerId(seat),
                    proposal: engine_multiplayer::ModalProposal {
                        instance: modal.instance(),
                        kind: kind(),
                        result: DialogResult::Completed,
                        requested_frame: 0,
                    },
                })
                .unwrap();
            assert_eq!(
                gate.poll(Some(&modal)),
                (seat == 2).then_some(DialogResult::Completed)
            );
            if seat != 2 {
                assert!(matches!(
                    outgoing.try_recv().unwrap(),
                    NetOutbound::ModalProgress(_)
                ));
            }
        }
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalDecision(_)
        ));
        assert_eq!(gate.poll(Some(&modal)), None);
        assert!(outgoing.try_recv().is_err());
    }

    #[test]
    fn progress_names_reach_clients_without_dismissing_the_scroll() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, _client_out) = fixture();
        for net in [&host, &client] {
            net.set_modal_player_count(3);
            net.set_modal_player_names(vec!["Alice".into(), "Bob".into(), "Carol".into()]);
        }
        // The host's transport published both peers into its simulation; the
        // client published nothing, because a client never decides the barrier.
        host.session_seats().publish(0b111);
        let host_modal = bind_modal(&host, kind(), true);
        assert!(matches!(
            host_out.try_recv().unwrap(),
            NetOutbound::ModalProgress(_)
        ));
        let client_modal = bind_modal(&client, kind(), false);
        assert_eq!(
            host_modal.publish(DialogResult::Completed).unwrap(),
            ModalPublication::HostVoteQueued
        );
        let NetOutbound::ModalProgress(progress) = host_out.try_recv().unwrap() else {
            panic!("missing progress")
        };
        client_in.send(NetEvent::ModalProgress(progress)).unwrap();
        assert_eq!(client_modal.poll_remote_dismissal(), None);
        // The peer names only the seats it can vouch for: the host whose
        // decision it awaits. It does not name itself, and it cannot name a
        // seat whose participation it never saw published.
        assert_eq!(
            client_modal.waiting_message(),
            "Waiting for the host to continue..."
        );
        // The host counts the seats in its simulation. Its countdown starts
        // when the session first observes the page blocked, so the message here
        // names the seats and the next one carries the remaining budget.
        let host_message = host_modal.waiting_message();
        assert_eq!(host_message, "Waiting for Bob, Carol...");
        host_in
            .send(NetEvent::ModalProposal {
                from: PlayerId(1),
                proposal: engine_multiplayer::ModalProposal {
                    instance: host_modal.instance(),
                    kind: kind(),
                    result: DialogResult::Completed,
                    requested_frame: 0,
                },
            })
            .unwrap();
        assert_eq!(host_modal.poll_remote_dismissal(), None);
        let NetOutbound::ModalProgress(progress) = host_out.try_recv().unwrap() else {
            panic!("missing progress")
        };
        client_in.send(NetEvent::ModalProgress(progress)).unwrap();
        assert_eq!(client_modal.poll_remote_dismissal(), None);
        // The host counts the seats in its simulation, not its roster: Carol
        // still owes the only answer the barrier is waiting for.
        let host_message = host_modal.waiting_message();
        assert!(
            host_message.starts_with("Waiting for Carol (continuing without them in ")
                && host_message.ends_with(" s)..."),
            "unexpected host wait message: {host_message}"
        );
    }

    /// The story path and the mission-end page ask one seat set, in one
    /// wording: a seat outside the simulation is named by neither, and a
    /// simulating one is named by both.
    #[test]
    fn terminal_and_story_pages_name_the_same_await_set() {
        let terminal = ModalKind::FinalDebriefing {
            text_id: robin_engine::player_command::DebriefingTextId::Win { index: 0 },
        };
        for kind in [kind(), terminal] {
            let (host, _incoming, _outgoing) = fixture();
            host.set_modal_player_count(2);
            host.set_modal_player_names(vec!["Desktop".into(), "Laptop".into()]);
            let modal = bind_modal(&host, kind.clone(), true);
            let mut gate = ModalDismissalGate::default();
            assert_eq!(
                gate.request(DialogResult::Completed, Some(&modal)),
                Some(DialogResult::Completed),
                "a page whose roster seat is outside the simulation decides at once"
            );
            assert!(!gate.is_pending(), "the page shows no wait at all");

            let (host, _incoming, _outgoing) = fixture();
            host.set_modal_player_count(2);
            host.set_modal_player_names(vec!["Desktop".into(), "Laptop".into()]);
            host.session_seats().publish(0b11);
            let modal = bind_modal(&host, kind.clone(), true);
            let mut gate = ModalDismissalGate::default();
            assert_eq!(gate.request(DialogResult::Completed, Some(&modal)), None);
            assert!(gate.is_pending());
            let message = modal.waiting_message();
            assert!(
                message.starts_with("Waiting for Laptop (continuing without them in ")
                    && message.ends_with(" s)..."),
                "unexpected wait message for {kind:?}: {message}"
            );
        }
    }

    #[test]
    fn client_ahead_of_host_opens_missing_story_with_host_identity_once() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.set_modal_player_count(2);
        client.set_modal_player_count(2);
        host.session_seats().publish(0b11);
        host.publish_frame(666);
        client.publish_frame(704);
        let host_modal = bind_modal(&host, kind(), true);
        let NetOutbound::ModalProgress(opening) = host_out.try_recv().unwrap() else {
            panic!("missing opening announcement")
        };
        // No local simulation effect survived reconstruction on the client.
        client
            .defer_modal_event(NetEvent::ModalProgress(opening.clone()))
            .unwrap();
        assert!(
            client
                .take_ready_story_announcements(665)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            client.take_ready_story_announcements(704).unwrap(),
            [kind()]
        );
        assert!(
            client
                .take_ready_story_announcements(704)
                .unwrap()
                .is_empty()
        );
        let client_modal = bind_modal(&client, kind(), false);
        assert_eq!(client_modal.instance(), host_modal.instance());
        assert_eq!(client_modal.poll_remote_dismissal(), None);
        assert_eq!(
            client_modal.publish(DialogResult::Completed).unwrap(),
            ModalPublication::ClientProposalQueued
        );
        let NetOutbound::ModalProposal(proposal) = client_out.try_recv().unwrap() else {
            panic!("missing client acknowledgement")
        };
        host_in
            .send(NetEvent::ModalProposal {
                from: PlayerId(1),
                proposal,
            })
            .unwrap();
        assert_eq!(host_modal.poll_remote_dismissal(), None);
        assert_eq!(
            host_modal.publish(DialogResult::Completed).unwrap(),
            ModalPublication::HostDecisionQueued
        );
        for event in host_out.try_iter() {
            if let NetOutbound::ModalDecision(decision) = event {
                client_in.send(NetEvent::ModalDecision(decision)).unwrap();
            }
        }
        assert_eq!(
            client_modal.poll_remote_dismissal(),
            Some(DialogResult::Completed)
        );
        client
            .defer_modal_event(NetEvent::ModalProgress(opening))
            .unwrap();
        assert!(
            client
                .take_ready_story_announcements(704)
                .unwrap()
                .is_empty(),
            "old progress must not reopen a dismissed story"
        );
    }

    #[test]
    fn paused_client_accepts_close_then_opens_next_scroll() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        host.set_modal_player_count(2);
        client.set_modal_player_count(2);
        host.session_seats().publish(0b11);
        let first = bind_modal(&host, kind(), true);
        let NetOutbound::ModalProgress(opening) = host_out.try_recv().unwrap() else {
            panic!("expected first opening");
        };
        client
            .defer_modal_event(NetEvent::ModalProgress(opening))
            .unwrap();
        assert_eq!(client.take_ready_story_announcements(0).unwrap(), [kind()]);
        let client_first = bind_modal(&client, kind(), false);
        let mut gate = ModalDismissalGate::default();
        // The host publishes the post-tick cursor on its next frame. A slower
        // client may already have opened the announced scroll while held at 0.
        host.publish_frame(1);
        assert_eq!(
            gate.request(DialogResult::Completed, Some(&client_first)),
            None
        );
        let NetOutbound::ModalProposal(proposal) = client_out.try_recv().unwrap() else {
            panic!("expected client acknowledgement");
        };
        host_in
            .send(NetEvent::ModalProposal {
                from: PlayerId(1),
                proposal,
            })
            .unwrap();
        assert_eq!(first.poll_remote_dismissal(), None);
        assert_eq!(
            first.publish(DialogResult::Completed).unwrap(),
            ModalPublication::HostDecisionQueued
        );
        let next_kind = ModalKind::PopupText { text_id: 8 };
        let next = bind_modal(&host, next_kind.clone(), true);
        // Deliver both the old close and the next opening after a network delay.
        for event in host_out.try_iter() {
            match event {
                NetOutbound::ModalDecision(decision) => {
                    assert_eq!(decision.decision_frame, 1);
                    client_in.send(NetEvent::ModalDecision(decision)).unwrap();
                }
                NetOutbound::ModalProgress(progress) => {
                    client_in.send(NetEvent::ModalProgress(progress)).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(client.current_frame(), 0);
        assert_eq!(
            gate.poll(Some(&client_first)),
            Some(DialogResult::Completed),
            "closing a paused story must not require advancing its frozen clock"
        );
        // Normal network ingress routes the remaining announcement after close.
        while let Ok(event) = client.try_recv_event() {
            client.defer_modal_event(event).unwrap();
        }
        assert!(client.take_ready_story_announcements(0).unwrap().is_empty());
        client.publish_frame(1);
        assert_eq!(
            client.take_ready_story_announcements(1).unwrap(),
            std::slice::from_ref(&next_kind)
        );
        let client_next = bind_modal(&client, next_kind, false);
        assert_eq!(client_next.instance(), next.instance());
    }

    #[test]
    fn client_only_closes_on_host_decision() {
        let (net, incoming, _outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        incoming
            .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                instance: modal.instance(),
                kind: kind(),
                result: DialogResult::Completed,
                decision_frame: 0,
            }))
            .unwrap();
        assert_eq!(modal.poll_remote_dismissal(), Some(DialogResult::Completed));
    }

    #[test]
    fn disconnected_publication_is_an_error_for_both_roles_and_preserves_instance() {
        for is_host in [false, true] {
            let (net, _incoming, outgoing) = fixture();
            let modal = bind_modal(&net, kind(), is_host);
            let instance = modal.instance();
            drop(outgoing);
            assert!(modal.publish(DialogResult::Aborted).is_err());
            assert_eq!(bind_modal(&net, kind(), is_host).instance(), instance);
        }
    }

    #[test]
    fn driver_gate_retains_failed_outcome_and_retries_without_another_ui_action() {
        for is_host in [false, true] {
            let (net, _incoming, outgoing) = fixture();
            drop(outgoing);
            let modal = bind_modal(&net, kind(), is_host);
            let mut gate = ModalDismissalGate::default();
            assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
            assert!(matches!(
                &gate.state,
                DismissalState::Pending {
                    result: DialogResult::Aborted,
                    ..
                }
            ));
            assert!(gate.last_error.is_some());
            assert_eq!(gate.poll(Some(&modal)), None);
            assert_eq!(
                gate.poll(None),
                None,
                "lost transport must not become local authority"
            );
            assert!(gate.is_pending());

            // Replace only the disconnected channel fixture, retaining the same
            // session/occurrence identity. No second request/UI action is made.
            let (replacement, _incoming, outgoing) = fixture();
            let replacement = bind_modal(&replacement, kind(), is_host);
            assert_eq!(replacement.instance(), modal.instance());
            let completed = gate.poll(Some(&replacement));
            assert_eq!(completed, is_host.then_some(DialogResult::Aborted));
            assert!(matches!(
                outgoing.try_recv().unwrap(),
                NetOutbound::ModalDecision(engine_multiplayer::ModalDecision {
                    result: DialogResult::Aborted,
                    ..
                }) | NetOutbound::ModalProposal(engine_multiplayer::ModalProposal {
                    result: DialogResult::Aborted,
                    ..
                })
            ));
            assert_eq!(gate.poll(Some(&replacement)), None);
            assert!(
                outgoing.try_recv().is_err(),
                "never resend an accepted outcome"
            );
            assert_eq!(gate.is_pending(), !is_host);
        }
    }

    #[test]
    fn driver_gate_waits_for_authority_and_delivers_its_result_once() {
        let (net, incoming, outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
        assert!(matches!(gate.state, DismissalState::AwaitingAuthority));
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProposal { .. }
        ));
        assert_eq!(gate.poll(Some(&modal)), None);
        assert!(outgoing.try_recv().is_err());
        incoming
            .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                instance: modal.instance(),
                kind: kind(),
                result: DialogResult::Completed,
                decision_frame: 0,
            }))
            .unwrap();
        assert_eq!(gate.poll(Some(&modal)), Some(DialogResult::Completed));
        assert_eq!(gate.poll(Some(&modal)), None);
        assert!(!gate.is_pending());
    }

    #[test]
    fn driver_gate_local_completion_is_one_shot() {
        let mut gate = ModalDismissalGate::default();
        assert_eq!(
            gate.request(DialogResult::Completed, None),
            Some(DialogResult::Completed)
        );
        assert_eq!(gate.poll(None), None);
        assert!(!gate.is_pending());
    }

    #[test]
    fn authoritative_decision_can_complete_a_failed_proposal_without_resending() {
        let (net, incoming, outgoing) = fixture();
        drop(outgoing);
        let modal = bind_modal(&net, kind(), false);
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
        incoming
            .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                instance: modal.instance(),
                kind: kind(),
                result: DialogResult::Completed,
                decision_frame: 0,
            }))
            .unwrap();
        assert_eq!(gate.poll(Some(&modal)), Some(DialogResult::Completed));
        assert_eq!(gate.poll(Some(&modal)), None);
    }

    #[test]
    fn an_expired_acknowledgement_is_recorded_with_no_modal_surface_bound() {
        let _events = crate::observability::isolate_session_events();
        let (net, _incoming, _outgoing) = fixture();
        net.set_modal_player_count(2);
        net.session_seats().publish(0b11);
        let kind = ModalKind::PopupText { text_id: 17 };
        net.modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let instance = net.present_modal(&kind, true).unwrap();
        net.submit_modal_outcome(instance, &kind, DialogResult::Completed, true)
            .unwrap();
        let since =
            crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        // No `ModalNet` is constructed: nothing is bound to a modal surface, and
        // the session still records the page it continued past.
        net.service_modal_session(true, 1_000, &mut |_, _, _| {})
            .unwrap();
        net.service_modal_session(true, 301_000, &mut crate::game_session::record_modal_expiry)
            .unwrap();
        let page = crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        let expired: Vec<&serde_json::Value> = page
            .events
            .iter()
            .filter(|event| event["kind"] == "modal_expired")
            .collect();
        assert_eq!(expired.len(), 1, "{page:?}");
        assert!(expired[0]["seat"].is_null(), "{page:?}");
        assert_eq!(
            expired[0]["detail"]["missing_seats"],
            serde_json::json!([1]),
            "{page:?}"
        );
    }

    #[test]
    fn retained_outcome_cannot_publish_into_a_different_modal_occurrence() {
        let (net, _incoming, outgoing) = fixture();
        net.session_seats().publish(0b11);
        drop(outgoing);
        let modal = bind_modal(&net, kind(), true);
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
        let (replacement, _incoming, outgoing) = fixture();
        let wrong_modal = bind_modal(&replacement, ModalKind::PopupText { text_id: 8 }, true);
        assert_eq!(gate.poll(Some(&wrong_modal)), None);
        assert!(outgoing.try_recv().is_err());
        assert!(gate.is_pending());
        assert!(
            gate.last_error
                .as_ref()
                .unwrap()
                .contains("identity changed")
        );
    }

    #[test]
    fn modal_service_error_does_not_panic_and_queues_fatal_for_the_mission_drain() {
        let (net, incoming, _outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        // Two conflicting authoritative decisions for one occurrence: the
        // second is a genuine session error (the first is retained).
        for result in [DialogResult::Completed, DialogResult::Aborted] {
            incoming
                .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                    instance: modal.instance(),
                    kind: kind(),
                    result,
                    decision_frame: 0,
                }))
                .unwrap();
        }
        // No panic: the surface stays open this tick, the failure is queued
        // as a Fatal for the mission drain (the transport-Fatal path), and
        // the first decision is not lost.
        assert_eq!(modal.poll_remote_dismissal(), None);
        assert_eq!(
            net.modal_decision(modal.instance(), &kind()).unwrap(),
            Some(DialogResult::Completed)
        );
        match net.try_recv_event() {
            Ok(NetEvent::Fatal(fatal)) => assert!(
                fatal
                    .to_string()
                    .contains("conflicting authoritative modal decisions"),
                "unexpected fatal: {fatal}"
            ),
            other => panic!("expected queued fatal, got {other:?}"),
        }
        // The retained decision still delivers on the next poll.
        assert_eq!(modal.poll_remote_dismissal(), Some(DialogResult::Completed));
    }

    #[test]
    fn dismissal_gate_poll_service_error_surfaces_fatal_instead_of_panicking() {
        let (net, incoming, outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Completed, Some(&modal)), None);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProposal(_)
        ));
        for result in [DialogResult::Completed, DialogResult::Aborted] {
            incoming
                .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                    instance: modal.instance(),
                    kind: kind(),
                    result,
                    decision_frame: 0,
                }))
                .unwrap();
        }
        // No panic and no silent wedge: the gate keeps waiting this tick,
        // but the error is queued as a fatal the mission drain will fail on.
        assert_eq!(gate.poll(Some(&modal)), None);
        assert!(gate.is_pending());
        match net.try_recv_event() {
            Ok(NetEvent::Fatal(fatal)) => assert!(
                fatal.to_string().contains("modal session control failed"),
                "unexpected fatal: {fatal}"
            ),
            other => panic!("expected queued fatal, got {other:?}"),
        }
    }

    #[test]
    fn dismissal_gate_second_request_is_ignored_without_panicking() {
        let (net, incoming, outgoing) = fixture();
        let modal = bind_modal(&net, kind(), false);
        let mut gate = ModalDismissalGate::default();
        assert_eq!(gate.request(DialogResult::Completed, Some(&modal)), None);
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            NetOutbound::ModalProposal(_)
        ));
        // A repeat request (second dismissal input in one frame, or a tick
        // after the outcome was recorded) must not panic: the first outcome
        // is retained, no second proposal is sent, and the gate stays
        // pending on it.
        assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
        assert!(gate.is_pending());
        assert!(outgoing.try_recv().is_err(), "no second proposal");
        assert!(
            gate.last_error
                .as_ref()
                .unwrap()
                .contains("ignoring repeat")
        );
        // The retained first outcome is the one the host decision closes on.
        incoming
            .send(NetEvent::ModalDecision(engine_multiplayer::ModalDecision {
                instance: modal.instance(),
                kind: kind(),
                result: DialogResult::Completed,
                decision_frame: 0,
            }))
            .unwrap();
        assert_eq!(gate.poll(Some(&modal)), Some(DialogResult::Completed));
        // Even after completion, a stray repeat request is a logged no-op.
        assert_eq!(gate.request(DialogResult::Aborted, Some(&modal)), None);
        assert!(outgoing.try_recv().is_err());
    }

    #[test]
    fn modal_binding_failure_does_not_panic_and_queues_fatal() {
        let (net, _incoming, _outgoing, _cursor, _snapshot) = NetChannels::new();
        // No session identity installed: binding a story modal must fail
        // without panicking per-frame UI code.
        assert!(ModalNet::try_new(&net, kind(), false).is_err());
        let modal = ModalNet::new(&net, kind(), false);
        assert_eq!(modal.instance().occurrence, 0, "placeholder identity");
        match net.try_recv_event() {
            Ok(NetEvent::Fatal(fatal)) => assert!(
                fatal
                    .to_string()
                    .contains("failed to bind multiplayer modal"),
                "unexpected fatal: {fatal}"
            ),
            other => panic!("expected queued fatal, got {other:?}"),
        }
    }

    /// A filtered item (zero dialogue sentences in production) gets no
    /// widget on either peer: the client proposes `Completed` and retires
    /// locally, the host decides and retires, and both barriers clear with
    /// each occurrence completed exactly once — here the same kind twice in
    /// a row, so occurrence identity must advance exactly once per item.
    #[test]
    fn filtered_item_auto_completes_without_widget() {
        let (host, host_in, host_out) = fixture();
        let (client, client_in, client_out) = fixture();
        for net in [&host, &client] {
            net.set_modal_player_count(2);
            net.session_seats().publish(0b11);
        }
        let story = kind();
        host.modal_effect_admission()
            .admit(&[story.clone(), story.clone()])
            .unwrap();
        let mut proposals = Vec::new();
        let mut decisions = Vec::new();
        for occurrence in [1u64, 2u64] {
            let host_instance = host.present_modal(&story, true).unwrap();
            assert_eq!(host_instance.occurrence, occurrence);
            let NetOutbound::ModalProgress(opening) = host_out.try_recv().unwrap() else {
                panic!("missing opening announcement")
            };
            client
                .defer_modal_event(NetEvent::ModalProgress(opening))
                .unwrap();
            assert_eq!(
                client.take_ready_story_announcements(0).unwrap(),
                [story.clone()]
            );
            assert!(
                client.story_barrier_pending(),
                "announcement alone must hold the client barrier"
            );
            // No widget is constructed on the client: auto-completion
            // proposes Completed and retires the local projection at once.
            assert_eq!(
                retire_unrenderable_modal(&client, &story, false),
                Some(host_instance)
            );
            assert!(!client.story_barrier_pending());
            let NetOutbound::ModalProposal(proposal) = client_out.try_recv().unwrap() else {
                panic!("missing auto-completion proposal")
            };
            assert_eq!(proposal.result, DialogResult::Completed);
            assert_eq!(proposal.instance, host_instance);
            proposals.push(proposal.clone());
            // Exactly once: a repeat retirement sends nothing.
            assert_eq!(retire_unrenderable_modal(&client, &story, false), None);
            assert!(client_out.try_recv().is_err());
            // The host copy also gets no widget: it decides Completed (so a
            // renderable client copy would close) and retires its instance.
            host_in
                .send(NetEvent::ModalProposal {
                    from: PlayerId(1),
                    proposal,
                })
                .unwrap();
            host.service_modal_session(true, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                retire_unrenderable_modal(&host, &story, true),
                Some(host_instance)
            );
            assert!(!host.story_barrier_pending());
            let mut decided = Vec::new();
            for message in host_out.try_iter() {
                match message {
                    NetOutbound::ModalDecision(decision) => decided.push(decision),
                    NetOutbound::ModalProgress(_) => {}
                    other => panic!("unexpected host output {other:?}"),
                }
            }
            assert_eq!(decided.len(), 1, "exactly one host decision per occurrence");
            assert_eq!(decided[0].instance, host_instance);
            decisions.push(decided[0].clone());
            client_in
                .send(NetEvent::ModalDecision(decided[0].clone()))
                .unwrap();
            client
                .service_modal_session(false, 0, &mut |_, _, _| {})
                .unwrap();
            assert_eq!(
                client.modal_decision(host_instance, &story).unwrap(),
                Some(DialogResult::Completed)
            );
            assert!(!host.story_barrier_pending());
            assert!(!client.story_barrier_pending());
        }
        assert_eq!(proposals.len(), 2);
        assert_eq!(decisions.len(), 2);
        assert_ne!(proposals[0].instance, proposals[1].instance);
    }
}
