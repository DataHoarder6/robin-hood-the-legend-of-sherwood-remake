//! Multiplayer session gate state owned by the timeline: ordered admission,
//! the host frame clock with its exactly-once hash publication, and the last
//! rollback telemetry sample.
//!
//! None of this participates in deterministic engine state or the wire format.
//! Transitions that must also discard network reconciliation samples stay on
//! `TimelineRuntime`, which sequences both owners.
use super::MultiplayerAdmission;
use super::timing::{MultiplayerTiming, ScheduleAcceptance};
use crate::game_session::multiplayer::{
    MultiplayerAdmissionEvent, MultiplayerRollbackTelemetry, MultiplayerSessionError,
    SessionProtocolFailure,
};
use serde::Serialize;

/// How long one admission phase may wait for the next message before the
/// session is declared broken. Sized above the host's 120 s load budget and its
/// one ready-barrier extension, so a healthy but slow peer is never cut off.
pub(in crate::game_session) const ADMISSION_BUDGET_MS: u64 = 180_000;

/// How far ahead of this peer's epoch clock a `BeginSim` start may lie and
/// still be admitted. The honest mint is 500 ms after the barrier commits
/// (100 ms for a seat connection's recomputed begin), so 30 s is sixty times
/// the honest lead: it absorbs clock disagreement far beyond ordinary NTP
/// error while staying a quarter of the host's 120 s ready budget and a
/// sixth of the 180 s admission watchdog. Beyond it, the stored gate would
/// freeze every client until that watchdog kills the session, so admission
/// refuses loudly instead. Refusal, never clamping: rewriting the epoch
/// locally would make peers open the gate on different frames.
///
/// Past epochs are deliberately not refused. They cannot freeze anyone —
/// the gate opens on the first poll at or after receipt — and cached-begin
/// replay legitimately carries the original (past) epoch.
pub(in crate::game_session) const BEGIN_SIM_START_SKEW_WINDOW_MS: u64 = 30_000;

/// Disposition of one host clock sample at the schedule-accept callsite.
/// Kept as a value with a predicate (rather than matched by variant at
/// call sites) because the timing owner modules are private to `runtime`;
/// the predicate is the whole contract the callsite needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::game_session) enum HostScheduleOutcome {
    /// Installed as the pacing schedule.
    Accepted,
    /// Dropped (stale, implausible delay, or an isolated far-future
    /// sample); the last good schedule still governs pacing.
    Ignored,
    /// Dropped as far-future, and the consecutive-rejection latch is set:
    /// only a snapshot adoption can re-anchor this peer.
    ResyncRequested,
}

impl HostScheduleOutcome {
    /// Whether the caller should request the authoritative snapshot
    /// resync for this sample (subject to its own reconnect/admission
    /// guards, which are what make the request exactly-once per recovery).
    pub(in crate::game_session) fn requests_snapshot_resync(self) -> bool {
        matches!(self, Self::ResyncRequested)
    }
}

#[derive(Debug, Serialize)]
pub(in crate::game_session) struct MultiplayerSync {
    pub(super) admission: MultiplayerAdmission,
    pub(super) timing: MultiplayerTiming,
    /// Frame of the accepted `BeginSim` barrier. Retained after the gate opens
    /// so `/state` can report the one start boundary this mission used.
    begin_sim_frame: Option<u32>,
    /// The admission phase that is waiting and when it started, in process
    /// uptime milliseconds. Cleared whenever the session runs, so each phase
    /// gets its own budget instead of sharing one long wait.
    #[serde(skip)]
    admission_wait: Option<(MultiplayerAdmission, u32)>,
    /// Process-side diagnostics from the most recent network rollback.
    #[serde(skip)]
    last_rollback: Option<MultiplayerRollbackTelemetry>,
}

impl MultiplayerSync {
    pub(super) fn new(wait_for_multiplayer_start: bool, local_is_host: bool) -> Self {
        Self {
            admission: match (wait_for_multiplayer_start, local_is_host) {
                (false, _) => MultiplayerAdmission::NotRequired,
                (true, true) => MultiplayerAdmission::HostWaitingForBegin,
                (true, false) => MultiplayerAdmission::PeerWaitingForSnapshot,
            },
            timing: MultiplayerTiming::default(),
            begin_sim_frame: None,
            admission_wait: None,
            last_rollback: None,
        }
    }

    pub(in crate::game_session) fn admission(&self) -> MultiplayerAdmission {
        self.admission
    }

    pub(in crate::game_session) fn begin_sim_frame(&self) -> Option<u32> {
        self.begin_sim_frame
    }

    /// One mission accepts one start barrier; a resynchronized replacement
    /// mission records its own release.
    pub(in crate::game_session) fn record_begin_sim(&mut self, frame: u32) {
        self.begin_sim_frame = Some(frame);
    }

    pub(in crate::game_session) fn timing(&self) -> &MultiplayerTiming {
        &self.timing
    }

    pub(in crate::game_session) fn timing_mut(&mut self) -> &mut MultiplayerTiming {
        &mut self.timing
    }

    pub(in crate::game_session) fn last_rollback(&self) -> Option<&MultiplayerRollbackTelemetry> {
        self.last_rollback.as_ref()
    }

    pub(in crate::game_session) fn record_rollback(
        &mut self,
        rollback: MultiplayerRollbackTelemetry,
    ) {
        self.last_rollback = Some(rollback);
    }

    /// Refuse a `BeginSim` whose start epoch lies beyond
    /// [`BEGIN_SIM_START_SKEW_WINDOW_MS`] ahead of `now_epoch_ms`. Called at
    /// admission receipt (before the barrier is stored) and again from
    /// [`Self::admission_paused`] as a backstop for a stored gate, so a
    /// far-future start fails in the same drain instead of after the
    /// 180 s watchdog. The error reuses the admission-ordering shape with
    /// the barrier as the offending event.
    pub(in crate::game_session) fn checked_begin_sim_start(
        &self,
        frame: u32,
        start_epoch_ms: u64,
        now_epoch_ms: u64,
    ) -> Result<(), MultiplayerSessionError> {
        if start_epoch_ms <= now_epoch_ms.saturating_add(BEGIN_SIM_START_SKEW_WINDOW_MS) {
            return Ok(());
        }
        tracing::warn!(
            frame,
            start_epoch_ms,
            now_epoch_ms,
            window_ms = BEGIN_SIM_START_SKEW_WINDOW_MS,
            "multiplayer: refused BeginSim with start epoch beyond skew window"
        );
        Err(SessionProtocolFailure::AdmissionOrdering {
            state: self.admission,
            event: MultiplayerAdmissionEvent::BeginSim {
                frame,
                start_epoch_ms,
            },
        }
        .into())
    }

    /// Advance the wall-clock release gate and report whether simulation must
    /// remain held for multiplayer admission.
    ///
    /// A phase that waits longer than [`ADMISSION_BUDGET_MS`] fails the session:
    /// the message that would release it belongs to a peer that is gone, and
    /// waiting forever leaves the player on a loaded but frozen mission.
    pub(in crate::game_session) fn admission_paused(
        &mut self,
        now_epoch_ms: u64,
        now_uptime_ms: u32,
    ) -> Result<bool, MultiplayerSessionError> {
        if let MultiplayerAdmission::WaitingForStart {
            frame,
            start_epoch_ms,
        } = self.admission
        {
            self.checked_begin_sim_start(frame, start_epoch_ms, now_epoch_ms)?;
        }
        if let MultiplayerAdmission::WaitingForStart {
            frame,
            start_epoch_ms,
        } = self.admission
            && now_epoch_ms >= start_epoch_ms
        {
            self.admission
                .apply(MultiplayerAdmissionEvent::StartGateOpened {
                    frame,
                    start_epoch_ms,
                })?;
        }
        if matches!(
            self.admission,
            MultiplayerAdmission::NotRequired | MultiplayerAdmission::Running
        ) {
            self.admission_wait = None;
            return Ok(false);
        }
        let state = self.admission;
        let started = match self.admission_wait {
            Some((waiting, started)) if waiting == state => started,
            _ => {
                self.admission_wait = Some((state, now_uptime_ms));
                now_uptime_ms
            }
        };
        let waited_ms = u64::from(now_uptime_ms.saturating_sub(started));
        if waited_ms >= ADMISSION_BUDGET_MS {
            crate::observability::event(
                crate::observability::EventKind::BarrierExpired,
                format!(
                    "multiplayer: admission barrier expired after {waited_ms} ms in {}",
                    state.label()
                ),
            )
            .field("state", state.wire_name())
            .field("waited_ms", waited_ms)
            .field("budget_ms", ADMISSION_BUDGET_MS)
            .warn()
            .record();
            return Err(SessionProtocolFailure::AdmissionTimeout { state, waited_ms }.into());
        }
        Ok(true)
    }

    /// Admit one host clock sample and report its disposition.
    ///
    /// `local_frame` is the timeline cursor at receipt; it only feeds the
    /// diagnostic deadline delta, never the accepted schedule itself.
    /// `ResyncRequested` means repeated far-future rejections latched in
    /// the timing owner: the host is permanently beyond this peer's
    /// prediction window (a free-running headless host reaches that state
    /// immediately) and the caller must request the existing authoritative
    /// snapshot resync instead of sitting at the prediction limit forever.
    /// The latch stays set until the resync's generation boundary clears
    /// it, so callers see it repeated for as long as samples keep racing;
    /// actually sending is the caller's to guard (not while reconnecting,
    /// not outside `Running`).
    pub(in crate::game_session) fn accept_host_frame_schedule(
        &mut self,
        frame: u32,
        delay_ms: u32,
        local_frame: u32,
    ) -> HostScheduleOutcome {
        let now_ms = crate::window::process_uptime_ms();
        match self
            .timing
            .accept_schedule(frame, delay_ms, now_ms, local_frame)
        {
            ScheduleAcceptance::Accepted => {
                tracing::info!(
                    host_clock_frame = frame,
                    ms_until_next_frame = delay_ms,
                    local_frame_at_receive = local_frame,
                    deadline_delta_ms_for_local_frame = self
                        .timing
                        .deadline_ms(local_frame)
                        .expect("schedule just installed")
                        - i64::from(now_ms),
                    "multiplayer: received host frame schedule"
                );
                HostScheduleOutcome::Accepted
            }
            ScheduleAcceptance::RejectedFarFuture if self.timing.host_ahead_resync_pending() => {
                tracing::warn!(
                    clock_frame = frame,
                    ms_until_next_frame = delay_ms,
                    local_frame,
                    current_sample_frame = self.timing.schedule_frame(),
                    consecutive_far_future_rejections = self.timing.far_future_rejections(),
                    "multiplayer: host clock beyond prediction window repeatedly; \
                     requesting authoritative snapshot resync"
                );
                HostScheduleOutcome::ResyncRequested
            }
            _ => {
                // Window rejections are warned at the timing choke point; this
                // trace covers every ignored sample without misnaming it stale.
                tracing::trace!(
                    clock_frame = frame,
                    current_sample_frame = self.timing.schedule_frame(),
                    local_frame,
                    "multiplayer: ignored host frame schedule"
                );
                HostScheduleOutcome::Ignored
            }
        }
    }

    /// Both graphical and headless drivers publish through this consuming
    /// transition. A failed send is not retried: NetChannels latches worker
    /// failure for the next ingress poll, just as before this extraction.
    pub(in crate::game_session) fn publish_timing(
        &mut self,
        transport: &crate::host::HostTransport,
        clock_frame: u32,
        remaining_sleep_ms: u32,
    ) {
        let Some(net) = transport.net() else { return };
        if transport.local_seat() != robin_engine::player_command::PlayerId::HOST {
            return;
        }
        let Some(sample) = self.timing.take_publication() else {
            return;
        };
        net.publish_frame(clock_frame);
        tracing::info!(
            hash_frame = sample.frame,
            clock_frame,
            remaining_sleep_ms,
            "multiplayer: host sending state hash timing sample"
        );
        if let Err(error) =
            net.send_state_hash(sample.frame, sample.hash, clock_frame, remaining_sleep_ms)
        {
            tracing::error!(%error, "multiplayer state hash publication failed");
        }
    }
}

robin_util::deny_deserialize!(
    MultiplayerSync,
    "multiplayer session gates are live timeline authority, not a saved game"
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_session::multiplayer::MultiplayerAdmissionEvent;

    /// The phases whose release belongs to another process: a peer's join and
    /// rejoin wait for `InitialSnapshot`, then for `BeginSim`, and a host waits
    /// for its peers' `BeginSim`. Each carries its own wording, so the expiry
    /// names the wait instead of a generic timeout.
    const INTER_PROCESS_WAITS: [(MultiplayerAdmission, &str); 3] = [
        (
            MultiplayerAdmission::PeerWaitingForSnapshot,
            "peer waiting for an initial snapshot",
        ),
        (
            MultiplayerAdmission::PeerWaitingForBegin {
                snapshot_frame: 8_101,
            },
            "peer waiting for BeginSim",
        ),
        (
            MultiplayerAdmission::HostWaitingForBegin,
            "host waiting for BeginSim",
        ),
    ];

    /// The injected uptime is the whole clock: a wait that never receives its
    /// message expires exactly at the budget and its error names the phase and
    /// the time spent, with the phase still un-adopted so expiry cannot pass
    /// for progress.
    #[test]
    fn every_inter_process_admission_wait_expires_naming_its_phase() {
        let _events = crate::observability::isolate_session_events();
        let budget = ADMISSION_BUDGET_MS as u32;
        for (waiting, label) in INTER_PROCESS_WAITS {
            let mut sync = MultiplayerSync::new(true, true);
            sync.admission = waiting;
            assert!(
                sync.admission_paused(0, 1_000).unwrap(),
                "{label} must hold simulation"
            );
            assert!(
                sync.admission_paused(0, 1_000 + budget - 1).unwrap(),
                "{label} is inside its budget"
            );
            let error = sync
                .admission_paused(0, 1_000 + budget)
                .expect_err("a phase that never progresses must end the session");
            assert!(
                matches!(
                    error,
                    MultiplayerSessionError::Protocol(
                        SessionProtocolFailure::AdmissionTimeout { state, waited_ms }
                    ) if state == waiting && waited_ms == ADMISSION_BUDGET_MS
                ),
                "{label} expired as {error:?}"
            );
            assert!(
                error.to_string().contains(label),
                "{label} must be named in {error}"
            );
            assert_eq!(
                sync.admission, waiting,
                "expiry ends the session; it does not adopt the phase"
            );
        }
    }

    /// `MultiplayerAdmission`'s snapshot frame is part of the phase identity, so
    /// a rejoin that adopts the host's snapshot starts the `BeginSim` budget
    /// afresh instead of inheriting what the snapshot wait already spent.
    #[test]
    fn a_phase_change_starts_a_full_budget() {
        let mut sync = MultiplayerSync::new(true, false);
        let budget = ADMISSION_BUDGET_MS as u32;
        // The snapshot wait spends its whole budget without progress.
        assert!(sync.admission_paused(0, 0).unwrap());
        assert!(sync.admission_paused(0, budget - 1).unwrap());
        sync.admission
            .apply(MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame: 8_101 })
            .unwrap();
        // The adoption anchors the `BeginSim` wait at `budget`, so the time the
        // snapshot wait spent is not charged to it.
        assert!(sync.admission_paused(0, budget).unwrap());
        assert!(
            sync.admission_paused(0, budget + budget - 1).unwrap(),
            "the adopted snapshot must not count against the BeginSim budget"
        );
        let error = sync
            .admission_paused(0, budget + budget)
            .expect_err("the second phase's own budget still expires");
        assert!(
            error.to_string().contains("peer waiting for BeginSim"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn beginsim_epoch_far_future_refused_at_admission() {
        let now = 1_000_000_000_000u64;
        let year_ms = 365 * 24 * 60 * 60 * 1_000u64;
        // Stored raw, a start a year ahead freezes the peer in
        // WaitingForStart until the 180 s watchdog kills the session.
        let mut sync = MultiplayerSync::new(true, false);
        sync.admission = MultiplayerAdmission::WaitingForStart {
            frame: 10,
            start_epoch_ms: now + year_ms,
        };
        let error = sync
            .admission_paused(now, 0)
            .expect_err("a start a year in the future must be refused immediately");
        assert!(
            matches!(
                error,
                MultiplayerSessionError::Protocol(SessionProtocolFailure::AdmissionOrdering { .. })
            ),
            "refused as {error:?}"
        );

        // At receipt the same start is refused before it is stored, naming
        // the waiting phase, and admission does not advance.
        for (start, admitted, label) in [
            (now + 100, true, "honest +100 ms start"),
            (now + 10_000, true, "moderate 10 s clock skew"),
            (
                now + BEGIN_SIM_START_SKEW_WINDOW_MS,
                true,
                "exactly at the skew window edge",
            ),
            (now - 10_000, true, "moderate skew into the past"),
            (now + year_ms, false, "a year ahead"),
            (
                now + BEGIN_SIM_START_SKEW_WINDOW_MS + 1,
                false,
                "one millisecond beyond the window",
            ),
        ] {
            let mut sync = MultiplayerSync::new(true, false);
            sync.admission = MultiplayerAdmission::PeerWaitingForBegin { snapshot_frame: 10 };
            let checked = sync.checked_begin_sim_start(10, start, now);
            if admitted {
                assert!(checked.is_ok(), "{label} must be admitted: {checked:?}");
                sync.admission
                    .apply(MultiplayerAdmissionEvent::BeginSim {
                        frame: 10,
                        start_epoch_ms: start,
                    })
                    .unwrap();
                assert_eq!(
                    sync.admission,
                    MultiplayerAdmission::WaitingForStart {
                        frame: 10,
                        start_epoch_ms: start,
                    },
                    "{label} must be stored as the gate"
                );
            } else {
                let error = checked.expect_err(&format!("{label} must be refused at admission"));
                assert!(
                    matches!(
                        error,
                        MultiplayerSessionError::Protocol(
                            SessionProtocolFailure::AdmissionOrdering { .. }
                        )
                    ),
                    "{label} refused as {error:?}"
                );
                assert_eq!(
                    sync.admission,
                    MultiplayerAdmission::PeerWaitingForBegin { snapshot_frame: 10 },
                    "{label} must not be stored"
                );
            }
        }

        // An honest start still opens its gate at the stored epoch, and a
        // moderately past start opens on the first poll.
        let mut sync = MultiplayerSync::new(true, false);
        sync.admission = MultiplayerAdmission::WaitingForStart {
            frame: 10,
            start_epoch_ms: now + 100,
        };
        assert!(sync.admission_paused(now, 0).unwrap());
        assert!(!sync.admission_paused(now + 100, 0).unwrap());
        let mut sync = MultiplayerSync::new(true, false);
        sync.admission = MultiplayerAdmission::WaitingForStart {
            frame: 10,
            start_epoch_ms: now - 10_000,
        };
        assert!(!sync.admission_paused(now, 0).unwrap());
    }

    /// A running session is never held, however long its uptime runs: the
    /// budget applies to a wait, not to the session.
    #[test]
    fn a_running_session_clears_the_wait_and_never_expires() {
        let mut sync = MultiplayerSync::new(true, false);
        sync.admission
            .apply(MultiplayerAdmissionEvent::InitialSnapshotAdopted { frame: 0 })
            .unwrap();
        sync.admission
            .apply(MultiplayerAdmissionEvent::BeginSim {
                frame: 0,
                start_epoch_ms: 0,
            })
            .unwrap();
        assert!(!sync.admission_paused(0, u32::MAX).unwrap());
        assert!(sync.admission_wait.is_none());
        // A session that requires no admission is never held either.
        let mut single_player = MultiplayerSync::new(false, false);
        assert!(!single_player.admission_paused(0, u32::MAX).unwrap());
    }

    /// The schedule-accept mapping the mission drain drives: honest samples
    /// are accepted, isolated far-future samples are ignored, and repeated
    /// far-future samples (the free-running headless host shape) report a
    /// latched resync request — repeatedly, until a generation boundary
    /// clears the latch, which is what lets the caller send exactly one
    /// reconnect per recovery.
    #[test]
    fn repeated_far_future_samples_report_latched_resync_until_generation_clears() {
        let mut sync = MultiplayerSync::new(true, false);
        assert_eq!(
            sync.accept_host_frame_schedule(10, 40, 10),
            HostScheduleOutcome::Accepted
        );
        assert_eq!(
            sync.accept_host_frame_schedule(100, 0, 10),
            HostScheduleOutcome::Ignored,
            "one far-future sample is transient evidence only"
        );
        assert_eq!(
            sync.accept_host_frame_schedule(125, 0, 10),
            HostScheduleOutcome::Ignored
        );
        assert_eq!(
            sync.accept_host_frame_schedule(150, 0, 10),
            HostScheduleOutcome::ResyncRequested
        );
        assert_eq!(
            sync.accept_host_frame_schedule(175, 0, 10),
            HostScheduleOutcome::ResyncRequested,
            "the latch reports repeatedly; the caller guards the actual send \
             while a reconnect is already in flight"
        );
        // Adoption clears the schedule, and with it the latch and streak:
        // one far-future sample in the new generation is transient again.
        sync.timing_mut().clear_schedule();
        assert_eq!(
            sync.accept_host_frame_schedule(200, 0, 10),
            HostScheduleOutcome::Ignored
        );
        // An honest sample in the new generation is accepted and resets
        // the streak, so a later isolated far-future sample still does
        // not pend a resync.
        assert_eq!(
            sync.accept_host_frame_schedule(11, 40, 11),
            HostScheduleOutcome::Accepted
        );
        assert_eq!(
            sync.accept_host_frame_schedule(150, 0, 11),
            HostScheduleOutcome::Ignored
        );
    }
}
