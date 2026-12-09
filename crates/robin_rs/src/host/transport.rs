//! Mission transport authority and snapshot lifecycle.
use super::*;

/// Mission-scoped transport authority. Admission installs the channel owner and
/// construction metadata together; later events can only advance named states.
///
/// ```compile_fail,E0616
/// let mut transport = robin_rs::host::HostTransport::default();
/// transport.net = None;
/// ```
///
/// ```compile_fail,E0616
/// let mut transport = robin_rs::host::HostTransport::default();
/// transport.local_seat = robin_engine::player_command::PlayerId::HOST;
/// ```
#[derive(Default)]
pub struct HostTransport {
    local_seat: engine_player_command::PlayerId,
    net: Option<crate::multiplayer::NetChannels>,
    mission_seed: Option<u64>,
    mission_sim_config: Option<engine_api::SimConfig>,
    speech_timing_locale: Option<String>,
    mission_id: Option<String>,
    synchronization: TransportSynchronization,
    /// Counts transport generations: every disconnect that holds simulation
    /// opens a new one. A prepare received on an earlier generation can never
    /// be committed by the current one.
    generation: u64,
    /// Verified full-mod bytes, VFS overlays, and cache lease for a
    /// host-distributed mission. Field order makes the network runtime stop
    /// before this mount is dropped with the enclosing transport.
    #[cfg(feature = "multiplayer")]
    distributed_mod: Option<crate::distributed_mod_admission::AdmittedDistributedMod>,
    /// Delayed Sherwood command boundary belongs to this transport lifetime.
    pending_campaign_exit: Option<crate::main_entry::PendingMultiplayerCampaignExit>,
}

/// Prepared transitions always hold simulation. Consuming their committed
/// payload keeps that hold until the replacement mission releases BeginSim.
#[derive(Default)]
enum TransportSynchronization {
    #[default]
    Running,
    AwaitingSnapshot,
    Prepared(PendingSnapshotTransition),
}

pub struct PendingSnapshotTransition {
    id: robin_engine::multiplayer::SnapshotTransitionId,
    payload: PendingSnapshotTransitionPayload,
    committed: bool,
    /// Bytes this prepare carried on the wire; the acknowledgement budget is
    /// derived from them (`robin_engine::multiplayer::TRANSITION_COMMIT_MS` plus
    /// one second per 64 KiB).
    wire_bytes: u64,
    /// The transport generation and instant that prepared this payload. A
    /// commit can only arrive on the generation that received the prepare, and
    /// only inside the payload's own budget.
    prepared_generation: u64,
    prepared_at: web_time::Instant,
    /// Reports an uncommitted drop. A field guard, not `Drop` on the payload
    /// itself, so `into_payload` can still move the payload out.
    abandonment: TransitionAbandonment,
}

/// A prepared transition dropped without a commit leaves its participant in the
/// old mission: it is exactly the fact a later reader cannot recover from the
/// replay alone, so the drop announces itself.
struct TransitionAbandonment {
    armed: bool,
    id: robin_engine::multiplayer::SnapshotTransitionId,
    variant: &'static str,
}

impl Drop for TransitionAbandonment {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        crate::observability::event(
            crate::observability::EventKind::TransitionDropped,
            format!(
                "multiplayer: prepared snapshot transition dropped without a commit ({})",
                self.variant
            ),
        )
        .field("id", self.id)
        .field("payload", self.variant)
        .warn()
        .record();
    }
}

impl PendingSnapshotTransition {
    pub(crate) fn kind(&self) -> PendingSnapshotTransitionKind {
        self.payload.kind()
    }
    pub(crate) fn new(
        id: robin_engine::multiplayer::SnapshotTransitionId,
        payload: PendingSnapshotTransitionPayload,
        wire_bytes: u64,
    ) -> Self {
        let variant = payload.kind().variant();
        Self {
            id,
            payload,
            committed: false,
            wire_bytes,
            prepared_generation: 0,
            prepared_at: web_time::Instant::now(),
            abandonment: TransitionAbandonment {
                armed: true,
                id,
                variant,
            },
        }
    }

    pub(crate) fn budget(&self) -> std::time::Duration {
        robin_engine::multiplayer::transition_budget(self.wire_bytes)
    }

    pub(crate) fn age(&self, now: web_time::Instant) -> std::time::Duration {
        now.saturating_duration_since(self.prepared_at)
    }

    /// Called by the authenticated transport event drain; the prepared payload
    /// and instance remain private and cannot be swapped after this admission.
    pub(crate) fn commit_authenticated(
        &mut self,
        id: robin_engine::multiplayer::SnapshotTransitionId,
    ) -> Result<(), String> {
        if self.id != id {
            return Err("snapshot transition commit does not match prepared payload".into());
        }
        if self.committed {
            return Err("snapshot transition was already committed".into());
        }
        self.committed = true;
        self.abandonment.armed = false;
        Ok(())
    }
}

pub enum PendingSnapshotTransitionPayload {
    Save {
        load: SnapshotSave,
    },
    CampaignExit {
        exit_code: robin_engine::game_operation::GameCode,
        /// Clients retain the exact decoded host engine so their campaign is
        /// identical before all participants enter the next mission. The
        /// host already owns that engine and therefore stores `None`.
        engine: Option<Box<robin_engine::engine::Engine>>,
    },
}

/// Wire-level identity of a prepared transition: its variant and, for a
/// campaign exit, its exit code. The payload bytes stay out of diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingSnapshotTransitionKind {
    Save,
    CampaignExit(robin_engine::game_operation::GameCode),
}

impl PendingSnapshotTransitionKind {
    /// Variant name shared by the session log, `/state` and the failure bundle.
    pub(crate) fn variant(self) -> &'static str {
        match self {
            Self::Save => "Save",
            Self::CampaignExit(_) => "CampaignExit",
        }
    }

    pub(crate) fn exit_code(self) -> Option<robin_engine::game_operation::GameCode> {
        match self {
            Self::Save => None,
            Self::CampaignExit(code) => Some(code),
        }
    }
}

impl PendingSnapshotTransitionPayload {
    pub(crate) fn kind(&self) -> PendingSnapshotTransitionKind {
        match self {
            Self::Save { .. } => PendingSnapshotTransitionKind::Save,
            Self::CampaignExit { exit_code, .. } => {
                PendingSnapshotTransitionKind::CampaignExit(*exit_code)
            }
        }
    }
}

pub enum SnapshotSave {
    Local(crate::main_entry::PreparedLoad),
    Remote {
        save: Box<crate::save_file::GameSaveFile>,
        /// The sender's declared state hash of the engine inside `save`. The
        /// load owner asserts it again after applying the save.
        state_hash: u64,
    },
}

/// A prepared transition that outlived its own budget. The caller fails the
/// session by name instead of waiting for the admission watchdog.
pub(crate) struct ExpiredSnapshotTransition {
    pub(crate) id: robin_engine::multiplayer::SnapshotTransitionId,
    pub(crate) age_ms: u64,
    pub(crate) budget_ms: u64,
}

/// Only the transport's committed take can create this process-local token.
pub(crate) struct CommittedSnapshotTransition(PendingSnapshotTransition);

impl serde::Serialize for CommittedSnapshotTransition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Diagnostic serialization deliberately carries no payload or authority.
        serializer.serialize_unit_struct("CommittedSnapshotTransition")
    }
}

robin_util::deny_deserialize!(
    CommittedSnapshotTransition,
    "committed transition cannot be deserialized"
);

impl CommittedSnapshotTransition {
    pub(crate) fn id(&self) -> robin_engine::multiplayer::SnapshotTransitionId {
        self.0.id
    }
    pub(crate) fn is_save(&self) -> bool {
        matches!(
            self.0.payload,
            PendingSnapshotTransitionPayload::Save { .. }
        )
    }
    pub(crate) fn into_payload(self) -> PendingSnapshotTransitionPayload {
        self.0.payload
    }
}

impl HostTransport {
    pub fn local_seat(&self) -> engine_player_command::PlayerId {
        self.local_seat
    }
    pub fn net(&self) -> Option<&crate::multiplayer::NetChannels> {
        self.net.as_ref()
    }
    pub fn mission_seed(&self) -> Option<u64> {
        self.mission_seed
    }
    pub fn mission_sim_config(&self) -> Option<engine_api::SimConfig> {
        self.mission_sim_config
    }
    pub fn speech_timing_locale(&self) -> Option<&str> {
        self.speech_timing_locale.as_deref()
    }
    pub fn mission_id(&self) -> Option<&str> {
        self.mission_id.as_deref()
    }
    pub fn reconnecting(&self) -> bool {
        !matches!(self.synchronization, TransportSynchronization::Running)
    }
    pub fn has_snapshot_transition(&self) -> bool {
        matches!(self.synchronization, TransportSynchronization::Prepared(_))
    }

    /// The prepared outer-mission transition this peer holds, if any. Both
    /// peers keep the authenticated id and payload until commit.
    pub(crate) fn pending_snapshot_transition(
        &self,
    ) -> Option<(
        robin_engine::multiplayer::SnapshotTransitionId,
        PendingSnapshotTransitionKind,
    )> {
        let TransportSynchronization::Prepared(pending) = &self.synchronization else {
            return None;
        };
        Some((pending.id, pending.payload.kind()))
    }

    /// Install one fully validated session before engine construction. Metadata
    /// and identity cannot be partially replaced by a subsequent Welcome.
    #[cfg(any(feature = "multiplayer", test))]
    pub(crate) fn install_session(
        &mut self,
        net: crate::multiplayer::NetChannels,
        seat: engine_player_command::PlayerId,
        mission_id: String,
        seed: u64,
        config: engine_api::SimConfig,
        speech_locale: Option<String>,
    ) {
        assert!(
            self.net.is_none(),
            "cannot overwrite a live multiplayer session"
        );
        assert!(
            !self.has_snapshot_transition(),
            "cannot install a session during a snapshot transition"
        );
        self.local_seat = seat;
        self.mission_id = Some(mission_id);
        self.mission_seed = Some(seed);
        self.mission_sim_config = Some(config);
        self.speech_timing_locale = speech_locale;
        net.set_modal_player_count(config.coop.players);
        net.set_gameplay_input_enabled(false);
        self.net = Some(net);
        self.synchronization = TransportSynchronization::Running;
    }

    pub(crate) fn confirm_local_seat(&self, seat: engine_player_command::PlayerId) {
        assert_eq!(
            self.local_seat, seat,
            "assigned seat changed after session admission"
        );
    }

    /// Hold simulation without losing the admitted seat, campaign, or runtime.
    ///
    /// This is a transport-generation boundary: a prepare received on the
    /// generation that just ended can never be committed again, because the
    /// host commits once and then rebuilds that generation's transport. The
    /// host re-sends a still-pending prepare on the replacement stream
    /// (`server.rs` reconnect opening), so dropping it here costs one
    /// re-acknowledgement and never a session.
    pub(crate) fn await_authoritative_snapshot(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.abandon_snapshot_transition("transport generation ended");
        self.synchronization = TransportSynchronization::AwaitingSnapshot;
    }

    /// A reconnected peer adopts the construction metadata of the mission the
    /// host is now running. The campaign moves the party between missions, so
    /// the replacement Welcome names a different mission than the one this
    /// process installed at setup; the authoritative snapshot replaces the
    /// engine anyway, so the host's metadata is the only true one.
    pub(crate) fn adopt_reconnected_mission_config(
        &mut self,
        mission_id: String,
        seed: u64,
        config: engine_api::SimConfig,
        speech_locale: Option<String>,
    ) {
        assert!(
            self.reconnecting(),
            "mission construction metadata is adopted only while waiting for a replacement"
        );
        self.mission_id = Some(mission_id);
        self.mission_seed = Some(seed);
        self.speech_timing_locale = speech_locale;
        self.mission_sim_config = Some(config);
        if let Some(net) = &self.net {
            net.set_modal_player_count(config.coop.players);
        }
    }

    /// Drop a prepare whose commit can no longer arrive, naming it in the log.
    ///
    /// This is the one reporter for such a drop: it knows why the commit is
    /// gone, so it disarms the payload's own guard rather than letting the same
    /// event be recorded twice, once without a reason.
    pub(crate) fn abandon_snapshot_transition(&mut self, reason: &'static str) {
        let TransportSynchronization::Prepared(mut pending) = std::mem::replace(
            &mut self.synchronization,
            TransportSynchronization::AwaitingSnapshot,
        ) else {
            return;
        };
        pending.abandonment.armed = false;
        let age = pending.age(web_time::Instant::now());
        crate::observability::event(
            crate::observability::EventKind::TransitionDropped,
            format!("multiplayer: dropping a prepared snapshot transition: {reason}"),
        )
        .seat(self.local_seat)
        .field("id", pending.id)
        .field("payload", pending.kind().variant())
        .field("generation", pending.prepared_generation)
        .field("committed", pending.committed)
        .field("age_ms", u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
        .warn()
        .record();
    }

    /// A prepared transition may not outlive its own budget. Returns the
    /// expired transition so the caller can fail the session by name instead of
    /// letting an admission watchdog discover the stall minutes later.
    pub(crate) fn expire_snapshot_transition(
        &mut self,
        now: web_time::Instant,
    ) -> Option<ExpiredSnapshotTransition> {
        if !matches!(
            &self.synchronization,
            TransportSynchronization::Prepared(pending) if !pending.committed
        ) {
            return None;
        }
        let TransportSynchronization::Prepared(mut pending) = std::mem::replace(
            &mut self.synchronization,
            TransportSynchronization::AwaitingSnapshot,
        ) else {
            unreachable!("checked above: the prepared payload is still in place");
        };
        let age = pending.age(now);
        if age < pending.budget() {
            self.synchronization = TransportSynchronization::Prepared(pending);
            return None;
        }
        let expired = ExpiredSnapshotTransition {
            id: pending.id,
            age_ms: u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
            budget_ms: u64::try_from(pending.budget().as_millis()).unwrap_or(u64::MAX),
        };
        // The session failure is the report; the guard must not add a second,
        // unreasoned drop event for the same payload.
        pending.abandonment.armed = false;
        Some(expired)
    }

    pub(crate) fn begin_simulation(&mut self) {
        assert!(
            !self.has_snapshot_transition(),
            "ordinary snapshot cannot complete a prepared transition"
        );
        self.synchronization = TransportSynchronization::Running;
    }
    pub(crate) fn prepare_snapshot_transition(&mut self, pending: PendingSnapshotTransition) {
        assert!(
            !self.has_snapshot_transition(),
            "snapshot transition already prepared"
        );
        crate::observability::event(
            crate::observability::EventKind::TransitionPrepared,
            format!(
                "multiplayer: snapshot transition prepared ({})",
                pending.kind().variant()
            ),
        )
        .seat(self.local_seat)
        .field("id", pending.id)
        .field("payload", pending.kind().variant())
        .field(
            "exit_code",
            pending.kind().exit_code().map(|code| format!("{code:?}")),
        )
        .record();
        let mut pending = pending;
        pending.prepared_generation = self.generation;
        pending.prepared_at = web_time::Instant::now();
        self.synchronization = TransportSynchronization::Prepared(pending);
    }
    pub(crate) fn commit_snapshot_transition(
        &mut self,
        id: robin_engine::multiplayer::SnapshotTransitionId,
    ) -> Result<(), String> {
        let committed = match &mut self.synchronization {
            TransportSynchronization::Prepared(pending) => pending.commit_authenticated(id),
            _ => Err("snapshot transition commit has no prepared payload".into()),
        };
        match &committed {
            Ok(()) => crate::observability::event(
                crate::observability::EventKind::TransitionCommitted,
                "multiplayer: snapshot transition committed",
            )
            .seat(self.local_seat)
            .field("id", id)
            .record(),
            Err(reason) => crate::observability::event(
                crate::observability::EventKind::TransitionAborted,
                format!("multiplayer: snapshot transition commit refused: {reason}"),
            )
            .seat(self.local_seat)
            .field("id", id)
            .field("reason", reason.clone())
            .error()
            .record(),
        }
        committed
    }
    #[cfg(feature = "multiplayer")]
    pub(crate) fn retain_distributed_mod(
        &mut self,
        admitted: crate::distributed_mod_admission::AdmittedDistributedMod,
    ) {
        assert!(
            self.distributed_mod.is_none(),
            "distributed mission content already admitted"
        );
        self.distributed_mod = Some(admitted);
    }
    pub(crate) fn defer_campaign_exit(
        &mut self,
        pending: crate::main_entry::PendingMultiplayerCampaignExit,
    ) {
        assert!(
            self.pending_campaign_exit.is_none(),
            "campaign exit already pending"
        );
        self.pending_campaign_exit = Some(pending);
    }
    pub(crate) fn pending_campaign_exit(
        &self,
    ) -> Option<&crate::main_entry::PendingMultiplayerCampaignExit> {
        self.pending_campaign_exit.as_ref()
    }
    pub(crate) fn take_campaign_exit_at(
        &mut self,
        frame: u32,
    ) -> Option<crate::main_entry::PendingMultiplayerCampaignExit> {
        if self
            .pending_campaign_exit
            .as_ref()
            .is_some_and(|pending| frame >= pending.not_before_frame)
        {
            self.pending_campaign_exit.take()
        } else {
            None
        }
    }
    pub(crate) fn preserve_session_for_next_mission(&mut self) {
        if let Some(net) = self.net.as_mut() {
            net.preserve_session_for_next_mission();
        }
    }
    #[cfg(test)]
    pub(crate) fn test_session(
        net: crate::multiplayer::NetChannels,
        seat: engine_player_command::PlayerId,
    ) -> Self {
        Self {
            net: Some(net),
            local_seat: seat,
            ..Self::default()
        }
    }
    #[cfg(test)]
    pub(crate) fn test_local_seat(&mut self, seat: engine_player_command::PlayerId) {
        self.local_seat = seat;
    }
    #[cfg(test)]
    pub(crate) fn test_drop_channels(&mut self) {
        self.net = None;
    }

    pub fn authoritative_transition_actions_enabled(&self) -> bool {
        !self.reconnecting() && self.local_seat == robin_engine::player_command::PlayerId::HOST
    }

    pub(crate) fn take_committed_snapshot_transition(
        &mut self,
    ) -> Option<CommittedSnapshotTransition> {
        if !matches!(&self.synchronization, TransportSynchronization::Prepared(pending) if pending.committed)
        {
            return None;
        }
        let TransportSynchronization::Prepared(pending) = std::mem::replace(
            &mut self.synchronization,
            TransportSynchronization::AwaitingSnapshot,
        ) else {
            unreachable!("checked committed preparation")
        };
        Some(CommittedSnapshotTransition(pending))
    }
}

#[cfg(test)]
mod transport_lifecycle_tests {
    use super::*;
    use robin_engine::multiplayer::{MultiplayerSessionId, SnapshotTransitionId};
    use robin_engine::player_command::PlayerId;

    fn installed(seat: PlayerId) -> HostTransport {
        let (channels, _incoming, _outgoing, _, _) = crate::multiplayer::NetChannels::new();
        let mut transport = HostTransport::default();
        transport.install_session(
            channels,
            seat,
            "leicester".into(),
            42,
            engine_api::SimConfig::default(),
            Some("en".into()),
        );
        transport
    }

    #[test]
    fn installed_transport_blocks_gameplay_until_admitted_at_restored_frame() {
        let (channels, _incoming, outgoing, _, _) = crate::multiplayer::NetChannels::new();
        let mut transport = HostTransport::default();
        transport.install_session(
            channels,
            PlayerId(1),
            "mission".into(),
            0,
            engine_api::SimConfig::default(),
            None,
        );
        let net = transport.net().unwrap();
        net.send_input(engine_player_command::PlayerCommand::Noop)
            .unwrap();
        assert!(outgoing.try_recv().is_err());
        net.send_ready_to_sim(133).unwrap();
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            robin_engine::multiplayer::NetOutbound::ReadyToSim { frame: 133 }
        ));
        net.publish_frame(133);
        net.set_gameplay_input_enabled(true);
        net.send_input(engine_player_command::PlayerCommand::Noop)
            .unwrap();
        assert!(matches!(
            outgoing.try_recv().unwrap(),
            robin_engine::multiplayer::NetOutbound::Input {
                origin_frame: 133,
                ..
            }
        ));
    }

    fn transition_id() -> SnapshotTransitionId {
        SnapshotTransitionId {
            session_id: MultiplayerSessionId([8; 32]),
            sequence: 1,
        }
    }

    fn prepare(transport: &mut HostTransport) {
        transport.prepare_snapshot_transition(PendingSnapshotTransition::new(
            transition_id(),
            PendingSnapshotTransitionPayload::CampaignExit {
                exit_code: robin_engine::game_operation::GameCode::LevelInterrupted,
                engine: None,
            },
            0,
        ));
    }

    #[test]
    fn reconnect_retains_admitted_identity_metadata_and_channels() {
        let mut transport = installed(PlayerId(2));
        let channel_address = transport.net().unwrap() as *const _;
        transport.await_authoritative_snapshot();
        assert!(transport.reconnecting());
        assert!(!transport.authoritative_transition_actions_enabled());
        assert_eq!(transport.local_seat(), PlayerId(2));
        assert_eq!(transport.mission_id(), Some("leicester"));
        assert_eq!(transport.mission_seed(), Some(42));
        assert_eq!(
            transport.mission_sim_config(),
            Some(engine_api::SimConfig::default())
        );
        assert_eq!(transport.speech_timing_locale(), Some("en"));
        assert_eq!(transport.net().unwrap() as *const _, channel_address);
        transport.confirm_local_seat(PlayerId(2));
        transport.begin_simulation();
        assert!(!transport.reconnecting());
        assert!(
            !transport.authoritative_transition_actions_enabled(),
            "a resumed peer never becomes the host"
        );
    }

    #[test]
    fn reconnect_adopts_the_hosts_replacement_mission_metadata() {
        let mut transport = installed(PlayerId(2));
        transport.await_authoritative_snapshot();
        let coop = engine_api::SimConfig {
            coop: robin_engine::coop::CoopRules {
                players: 4,
                ..engine_api::SimConfig::default().coop
            },
            ..engine_api::SimConfig::default()
        };
        transport.adopt_reconnected_mission_config(
            "cross3".to_owned(),
            99,
            coop,
            Some("lt".to_owned()),
        );
        assert_eq!(transport.mission_id(), Some("cross3"));
        assert_eq!(transport.mission_seed(), Some(99));
        assert_eq!(transport.speech_timing_locale(), Some("lt"));
        assert_eq!(transport.mission_sim_config(), Some(coop));
    }

    #[test]
    #[should_panic(expected = "adopted only while waiting for a replacement")]
    fn running_transport_refuses_replacement_mission_metadata() {
        let mut transport = installed(PlayerId(2));
        transport.adopt_reconnected_mission_config(
            "cross3".to_owned(),
            99,
            engine_api::SimConfig::default(),
            None,
        );
    }

    #[test]
    fn committed_payload_is_consumed_once_and_keeps_simulation_held() {
        let mut transport = installed(PlayerId::HOST);
        prepare(&mut transport);
        assert!(transport.take_committed_snapshot_transition().is_none());
        assert!(
            transport
                .commit_snapshot_transition(SnapshotTransitionId {
                    sequence: 2,
                    ..transition_id()
                })
                .is_err()
        );
        transport.await_authoritative_snapshot();
        assert!(
            !transport.has_snapshot_transition(),
            "a prepare belongs to the generation that received it; the replacement \
             stream re-sends it (server reconnect opening) rather than committing \
             across the boundary"
        );
        // The slot is free again, so the re-sent prepare is accepted.
        prepare(&mut transport);
        transport
            .commit_snapshot_transition(transition_id())
            .unwrap();
        assert!(
            transport
                .commit_snapshot_transition(transition_id())
                .is_err()
        );
        assert_eq!(
            transport.take_committed_snapshot_transition().unwrap().id(),
            transition_id()
        );
        assert!(transport.take_committed_snapshot_transition().is_none());
        assert!(!transport.has_snapshot_transition());
        assert!(transport.reconnecting());
        assert!(!transport.authoritative_transition_actions_enabled());
        transport.begin_simulation();
        assert!(transport.authoritative_transition_actions_enabled());
    }

    /// #43, the defence behind the generation boundary: a prepare that is still
    /// uncommitted past its own payload budget fails the session by name, so a
    /// lost commit is reported where it happened rather than by the admission
    /// watchdog minutes later.
    #[test]
    fn a_prepared_transition_expires_at_its_own_budget() {
        let mut transport = installed(PlayerId(1));
        prepare(&mut transport);
        let prepared_at = web_time::Instant::now();
        assert!(
            transport
                .expire_snapshot_transition(prepared_at + std::time::Duration::from_secs(59))
                .is_none(),
            "a transition inside its budget is not expired"
        );
        assert!(transport.has_snapshot_transition());
        let expired = transport
            .expire_snapshot_transition(
                prepared_at
                    + robin_engine::multiplayer::transition_budget(0)
                    + std::time::Duration::from_millis(1),
            )
            .expect("a transition past its budget expires");
        assert_eq!(expired.id, transition_id());
        assert_eq!(
            expired.budget_ms,
            u64::try_from(robin_engine::multiplayer::transition_budget(0).as_millis()).unwrap()
        );
        assert!(
            !transport.has_snapshot_transition(),
            "an expired transition no longer holds a start barrier"
        );
    }

    #[test]
    fn a_committed_transition_does_not_expire() {
        let mut transport = installed(PlayerId(1));
        prepare(&mut transport);
        transport
            .commit_snapshot_transition(transition_id())
            .unwrap();
        assert!(
            transport
                .expire_snapshot_transition(
                    web_time::Instant::now() + std::time::Duration::from_secs(3_600)
                )
                .is_none(),
            "the payload is committed; only its consumer may release it"
        );
    }

    #[test]
    #[should_panic(expected = "ordinary snapshot cannot complete a prepared transition")]
    fn ordinary_barrier_cannot_discard_prepared_payload() {
        let mut transport = installed(PlayerId::HOST);
        prepare(&mut transport);
        transport.begin_simulation();
    }

    #[test]
    #[should_panic(expected = "assigned seat changed after session admission")]
    fn late_assignment_cannot_rewrite_admitted_seat() {
        installed(PlayerId(2)).confirm_local_seat(PlayerId::HOST);
    }

    #[test]
    fn losing_test_channels_does_not_promote_a_waiting_peer() {
        let mut transport = installed(PlayerId(2));
        transport.await_authoritative_snapshot();
        transport.test_drop_channels();
        assert_eq!(transport.local_seat(), PlayerId(2));
        assert!(!transport.authoritative_transition_actions_enabled());
        transport.begin_simulation();
        assert!(
            !transport.authoritative_transition_actions_enabled(),
            "missing channels cannot turn a former client into a single-player host"
        );
    }
}
