//! Local multiplayer timing and exactly-once hash publication state.
//!
//! This owner does not participate in deterministic engine state or the wire
//! format. Both mission drivers use the same sampling/publication transitions.
use serde::{Deserialize, Serialize};

/// Furthest ahead of the local frame a host clock sample may name. This is
/// the existing prediction horizon: `prediction_limit_reached` already
/// refuses to extrapolate more than one hash-publication interval past a
/// sample, so a sample naming a frame further ahead describes a host more
/// than one interval in front of this peer. The peer catches up under the
/// last good (or no) schedule and the next sample re-anchors pacing once
/// the gap closes; storing the far sample instead would extrapolate every
/// deadline into the distant past and spin with the sleep clamped to 0.
///
/// The catch-up path only exists while the gap stays closable: once this
/// peer sits at the prediction limit and the host keeps advancing, every
/// further sample is rejected and the gap only grows — a permanent freeze
/// (a free-running headless host reaches it in well under a second). That
/// state is distinguished from a single bogus or transient sample by
/// [`FAR_FUTURE_REJECTIONS_BEFORE_RESYNC`]: repeated far-future rejections
/// latch a snapshot-resync request, and adopting the host snapshot
/// re-anchors this peer at the host frame instead of freezing forever.
const MAX_HOST_CLOCK_FRAMES_AHEAD: u32 = crate::multiplayer::STATE_HASH_INTERVAL;

/// Consecutive far-future rejections that prove the host is beyond this
/// peer's prediction window for good. One rejected sample can be a single
/// bogus packet or a sub-second lag the peer still closes under the last
/// good schedule; the next honest sample then resets the streak. Three in
/// a row span at least two further hash-publication intervals with no
/// accepted sample in between — by then a peer that could have caught up
/// under its last schedule would have, so the remaining recovery is the
/// authoritative snapshot, requested once and latched until adoption
/// clears it (see `host_ahead_resync_pending`).
const FAR_FUTURE_REJECTIONS_BEFORE_RESYNC: u32 = 3;

/// Largest honest `ms_until_next_frame`. The host publishes its remaining
/// frame sleep (`FrameClock::plan`), whose targets are 0 (fast-forward /
/// headless), 1 ms (engine fast-forward), 40 ms (normal) and
/// `SLOW_MOTION_FRAME_TIME_MS` (slow motion) minus elapsed time, so no
/// honest sample exceeds the slow-motion target. Anything larger would
/// pause the peer in `Running` for that long with no watchdog on the
/// host clock.
const MAX_MS_UNTIL_NEXT_FRAME: u32 = robin_engine::engine::SLOW_MOTION_FRAME_TIME_MS;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct HostFrameSchedule {
    frame: u32,
    deadline_ms: i64,
}

/// How one host clock sample was disposed of. Only `Accepted` installs a
/// new schedule; every rejection keeps the last good schedule (or none), so
/// a bogus sample can neither spin pacing nor pause it. `RejectedFarFuture`
/// additionally feeds the resync latch in [`MultiplayerTiming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScheduleAcceptance {
    Accepted,
    /// Older than the current schedule sample: a retransmission or a
    /// pre-resync leftover. Monotonicity is unchanged by the far-future
    /// window.
    RejectedStale,
    /// `ms_until_next_frame` beyond the largest honest host sleep.
    RejectedImplausibleDelay,
    /// Names a frame more than [`MAX_HOST_CLOCK_FRAMES_AHEAD`] ahead of the
    /// local timeline cursor.
    RejectedFarFuture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StateHashSample {
    pub(super) frame: u32,
    pub(super) hash: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(in crate::game_session) struct MultiplayerTiming {
    schedule: Option<HostFrameSchedule>,
    last_sample_frame: Option<u32>,
    pending_hash: Option<StateHashSample>,
    last_clock_ahead_log_ms: u32,
    last_sleep_correction_log_ms: u32,
    /// Consecutive far-future rejections since the last accepted sample.
    /// Reset by any acceptance, by the start anchor, and whenever the
    /// schedule is cleared for a snapshot generation.
    far_future_rejections: u32,
    /// Latched when `far_future_rejections` reaches
    /// [`FAR_FUTURE_REJECTIONS_BEFORE_RESYNC`]: the host is permanently
    /// beyond the prediction window and only a snapshot adoption can
    /// re-anchor this peer. Stays latched (so one recovery cannot be
    /// requested per sample) until an accepted sample, the start anchor,
    /// or a schedule clear proves a new generation has taken over.
    host_ahead_resync_pending: bool,
}

impl MultiplayerTiming {
    pub(in crate::game_session) fn schedule_frame(&self) -> Option<u32> {
        self.schedule.map(|sample| sample.frame)
    }

    pub(in crate::game_session) fn deadline_ms(&self, local_frame: u32) -> Option<i64> {
        let sample = self.schedule?;
        Some(
            sample.deadline_ms
                + (i64::from(local_frame) - i64::from(sample.frame))
                    * i64::from(robin_engine::engine::FRAME_TIME_MS),
        )
    }

    /// Extrapolate at most one normal publication interval. A host pause or
    /// delayed packet must not let a peer simulate an unbounded future.
    pub(in crate::game_session) fn prediction_limit_reached(&self, local_frame: u32) -> bool {
        self.schedule.is_some_and(|sample| {
            local_frame
                >= sample
                    .frame
                    .saturating_add(crate::multiplayer::STATE_HASH_INTERVAL)
        })
    }

    /// Waiting for a fresh clock still needs a normal UI/network poll cadence.
    pub(in crate::game_session) fn pacing_deadline_ms(
        &self,
        local_frame: u32,
        now_ms: u32,
    ) -> Option<i64> {
        if self.prediction_limit_reached(local_frame) {
            Some(i64::from(now_ms) + i64::from(robin_engine::engine::FRAME_TIME_MS))
        } else {
            self.deadline_ms(local_frame)
        }
    }

    /// Reading a shared story consumes wall time, not simulation time. Keep
    /// the last host frame watermark, but don't accumulate catch-up debt while
    /// both peers wait for the acknowledgements.
    pub(in crate::game_session) fn hold_story_clock(&mut self, local_frame: u32, now_ms: u32) {
        if let Some(sample) = &mut self.schedule {
            sample.deadline_ms = i64::from(now_ms)
                + i64::from(robin_engine::engine::FRAME_TIME_MS)
                + (i64::from(sample.frame) - i64::from(local_frame))
                    * i64::from(robin_engine::engine::FRAME_TIME_MS);
        }
    }

    /// Admit one host clock sample. `local_frame` is the timeline cursor at
    /// receipt. Samples outside the validated window (see the `MAX_*`
    /// constants) are dropped without storing them or moving pacing state,
    /// so they neither count as prediction progress nor replace the last
    /// good schedule; monotonicity rejection is unchanged. A far-future
    /// rejection is still dropped the same way — it never spins — but it
    /// feeds the consecutive-rejection streak that latches
    /// [`Self::host_ahead_resync_pending`] at
    /// [`FAR_FUTURE_REJECTIONS_BEFORE_RESYNC`].
    pub(super) fn accept_schedule(
        &mut self,
        frame: u32,
        delay_ms: u32,
        now_ms: u32,
        local_frame: u32,
    ) -> ScheduleAcceptance {
        if self
            .schedule_frame()
            .is_some_and(|previous| frame < previous)
        {
            return ScheduleAcceptance::RejectedStale;
        }
        if delay_ms > MAX_MS_UNTIL_NEXT_FRAME {
            tracing::warn!(
                clock_frame = frame,
                ms_until_next_frame = delay_ms,
                local_frame,
                max_ms_until_next_frame = MAX_MS_UNTIL_NEXT_FRAME,
                current_sample_frame = self.schedule_frame(),
                "multiplayer: rejected host frame schedule with implausible delay"
            );
            return ScheduleAcceptance::RejectedImplausibleDelay;
        }
        if frame > local_frame.saturating_add(MAX_HOST_CLOCK_FRAMES_AHEAD) {
            self.far_future_rejections = self.far_future_rejections.saturating_add(1);
            if self.far_future_rejections >= FAR_FUTURE_REJECTIONS_BEFORE_RESYNC {
                self.host_ahead_resync_pending = true;
            }
            tracing::warn!(
                clock_frame = frame,
                ms_until_next_frame = delay_ms,
                local_frame,
                max_frames_ahead = MAX_HOST_CLOCK_FRAMES_AHEAD,
                current_sample_frame = self.schedule_frame(),
                consecutive_far_future_rejections = self.far_future_rejections,
                resync_pending = self.host_ahead_resync_pending,
                "multiplayer: rejected host frame schedule beyond future window"
            );
            return ScheduleAcceptance::RejectedFarFuture;
        }
        self.schedule = Some(HostFrameSchedule {
            frame,
            deadline_ms: i64::from(now_ms) + i64::from(delay_ms),
        });
        self.far_future_rejections = 0;
        self.host_ahead_resync_pending = false;
        ScheduleAcceptance::Accepted
    }

    /// Whether repeated far-future rejections have proven the host beyond
    /// this peer's prediction window. Latched: once set it stays set until
    /// an accepted sample, the start anchor, or a schedule clear, so the
    /// caller requests at most one snapshot resync per recovery instead of
    /// one per rejected sample.
    pub(super) fn host_ahead_resync_pending(&self) -> bool {
        self.host_ahead_resync_pending
    }

    /// Consecutive far-future rejections since the last accepted sample.
    pub(super) fn far_future_rejections(&self) -> u32 {
        self.far_future_rejections
    }

    /// BeginSim is also the first authoritative clock anchor. A periodic hash
    /// may have been published before this peer connected, and an early story
    /// barrier can prevent the host from reaching the next hash boundary.
    pub(in crate::game_session) fn accept_start_schedule(
        &mut self,
        frame: u32,
        start_epoch_ms: u64,
        now_epoch_ms: u64,
        now_ms: u32,
    ) {
        if self.schedule.is_some() {
            return;
        }
        let deadline_ms = (i128::from(now_ms) + i128::from(start_epoch_ms)
            - i128::from(now_epoch_ms))
        .clamp(0, i128::from(u32::MAX)) as u32;
        self.schedule = Some(HostFrameSchedule {
            frame,
            deadline_ms: i64::from(deadline_ms),
        });
        // The start barrier is the anchor a snapshot adoption resyncs to:
        // a new generation starts with no far-future streak carried over
        // from the abandoned timeline (samples rejected while joining must
        // not pend a resync against the generation that just began).
        self.far_future_rejections = 0;
        self.host_ahead_resync_pending = false;
    }

    pub(super) fn clear_schedule(&mut self) {
        self.schedule = None;
        // A disconnect/adoption generation boundary: the latch that asked
        // for this generation must not survive into it.
        self.far_future_rejections = 0;
        self.host_ahead_resync_pending = false;
    }

    pub(in crate::game_session) fn sample_hash(
        &mut self,
        frame: u32,
        compute: impl FnOnce() -> u64,
    ) {
        if frame.is_multiple_of(crate::multiplayer::STATE_HASH_INTERVAL)
            && self.last_sample_frame != Some(frame)
        {
            self.last_sample_frame = Some(frame);
            self.pending_hash = Some(StateHashSample {
                frame,
                hash: compute(),
            });
        }
    }

    pub(super) fn take_publication(&mut self) -> Option<StateHashSample> {
        self.pending_hash.take()
    }

    pub(super) fn begin_host_frame(&mut self) {
        self.pending_hash = None;
    }

    pub(super) fn reset_for_resynchronization(&mut self) {
        self.last_sample_frame = None;
        self.pending_hash = None;
        self.far_future_rejections = 0;
        self.host_ahead_resync_pending = false;
    }

    pub(in crate::game_session) fn clock_ahead_log_due(&mut self, now_ms: u32) -> bool {
        log_due(&mut self.last_clock_ahead_log_ms, now_ms)
    }

    pub(in crate::game_session) fn sleep_correction_log_due(&mut self, now_ms: u32) -> bool {
        log_due(&mut self.last_sleep_correction_log_ms, now_ms)
    }
}

fn log_due(last_ms: &mut u32, now_ms: u32) -> bool {
    if now_ms.saturating_sub(*last_ms) < 1000 {
        return false;
    }
    *last_ms = now_ms;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_supplies_a_clock_without_a_periodic_hash() {
        let mut timing = MultiplayerTiming::default();
        timing.accept_start_schedule(0, 1_150, 1_000, 500);
        assert_eq!(timing.deadline_ms(0), Some(650));
        assert_eq!(timing.deadline_ms(1), Some(690));
        timing.accept_start_schedule(0, 1_150, 1_100, 700);
        assert_eq!(timing.deadline_ms(0), Some(650));
        assert_eq!(
            timing.accept_schedule(25, 10, 1_650, 25),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(25), Some(1_660));
        timing.clear_schedule();
        timing.accept_start_schedule(7, 2_000, 2_100, 1_700);
        assert_eq!(timing.deadline_ms(7), Some(1_600));
    }

    #[test]
    fn stale_schedule_cannot_replace_the_current_clock() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(25, 10, 100, 25),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(
            timing.accept_schedule(24, 900, 200, 25),
            ScheduleAcceptance::RejectedStale
        );
        assert_eq!(timing.deadline_ms(25), Some(110));
        assert_eq!(timing.deadline_ms(26), Some(150));
        assert_eq!(timing.deadline_ms(24), Some(70));
        assert_eq!(
            timing.accept_schedule(25, 20, 100, 25),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(25), Some(120));
    }

    #[test]
    fn delayed_host_clock_cannot_drive_unbounded_prediction_after_a_pause() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(26, 23, 1_000, 26),
            ScheduleAcceptance::Accepted
        );
        // No fresh clock arrives while the host is reading a scroll. Even
        // sixty seconds later, the client may not run thousands of ticks.
        let now = 61_000;
        let mut frame = 26;
        while !timing.prediction_limit_reached(frame) && timing.deadline_ms(frame).unwrap() <= now {
            frame += 1;
        }
        assert_eq!(frame, 51);
        assert_eq!(timing.pacing_deadline_ms(frame, now as u32), Some(now + 40));
        // Host resumes behind the predicted peer; the new sample remains
        // authoritative and keeps the peer held until its frame is due.
        assert_eq!(
            timing.accept_schedule(40, 20, now as u32, frame),
            ScheduleAcceptance::Accepted
        );
        assert!(!timing.prediction_limit_reached(frame));
        assert_eq!(timing.deadline_ms(frame), Some(now + 460));
    }

    #[test]
    fn shared_scroll_wait_does_not_become_fast_forward_debt() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(26, 0, 1_000, 26),
            ScheduleAcceptance::Accepted
        );
        for now in [1_200, 20_000, 61_000] {
            timing.hold_story_clock(30, now);
            assert_eq!(timing.deadline_ms(30), Some(i64::from(now) + 40));
            assert_eq!(timing.deadline_ms(31), Some(i64::from(now) + 80));
        }
        assert_eq!(timing.schedule_frame(), Some(26));
        assert_eq!(
            timing.accept_schedule(31, 20, 61_020, 31),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(31), Some(61_040));
        timing.clear_schedule();
        assert!(!timing.prediction_limit_reached(0));
        assert_eq!(timing.pacing_deadline_ms(0, 61_100), None);
    }

    #[test]
    fn sampling_and_publication_are_once_per_boundary() {
        let mut timing = MultiplayerTiming::default();
        timing.sample_hash(1, || panic!("not a hash boundary"));
        assert_eq!(timing.take_publication(), None);
        timing.sample_hash(25, || 123);
        timing.sample_hash(25, || panic!("duplicate sample"));
        assert_eq!(
            timing.take_publication(),
            Some(StateHashSample {
                frame: 25,
                hash: 123
            })
        );
        assert_eq!(timing.take_publication(), None);
        timing.begin_host_frame();
        timing.sample_hash(25, || panic!("paused frame must not resample"));
    }

    #[test]
    fn log_throttles_are_independent_and_do_not_change_deadlines() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(timing.deadline_ms(0), None);
        assert_eq!(
            timing.accept_schedule(0, 40, 0, 0),
            ScheduleAcceptance::Accepted
        );
        assert!(!timing.clock_ahead_log_due(999));
        assert!(timing.clock_ahead_log_due(1000));
        assert!(!timing.clock_ahead_log_due(1001));
        assert!(timing.sleep_correction_log_due(1001));
        assert!(!timing.sleep_correction_log_due(1999));
        assert!(timing.clock_ahead_log_due(2000));
        assert_eq!(timing.deadline_ms(0), Some(40));
    }

    #[test]
    fn resynchronization_discards_old_hash_and_allows_resampling() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(25, 10, 100, 25),
            ScheduleAcceptance::Accepted
        );
        timing.sample_hash(25, || 1);
        timing.reset_for_resynchronization();
        assert_eq!(timing.take_publication(), None);
        assert_eq!(timing.deadline_ms(25), Some(110));
        timing.sample_hash(25, || 2);
        assert_eq!(
            timing.take_publication(),
            Some(StateHashSample { frame: 25, hash: 2 })
        );
    }

    #[test]
    fn statehash_far_future_clock_frame_rejected_not_spun() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(10, 40, 1_000, 10),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(10), Some(1_040));
        // A clock frame of u32::MAX at local frame 10 must be dropped: stored,
        // it would put every extrapolated deadline ~170 years in the past
        // (sleep clamped to 0, spinning) and keep
        // `prediction_limit_reached` false forever.
        assert_eq!(
            timing.accept_schedule(u32::MAX, 0, 2_000, 10),
            ScheduleAcceptance::RejectedFarFuture
        );
        assert_eq!(timing.schedule_frame(), Some(10));
        assert_eq!(timing.deadline_ms(10), Some(1_040));
        assert!(timing.prediction_limit_reached(35));
        assert_eq!(timing.pacing_deadline_ms(35, 2_000), Some(2_040));
        // One bogus sample is not proof of a racing host: it neither pends
        // a resync nor counts toward unbounded prediction. The next honest
        // sample (one publication interval later from a paced host) is
        // accepted and resets the streak; only *repeated* far-future
        // rejections latch the resync (next test).
        assert_eq!(timing.far_future_rejections(), 1);
        assert!(!timing.host_ahead_resync_pending());
    }

    /// The headless-host deadlock shape: the host keeps advancing far past
    /// this peer's prediction limit, so every sample is rejected and the
    /// peer would sit at the limit forever. Repeated rejections latch
    /// exactly one resync request (the caller then adopts a host snapshot
    /// and re-anchors); the samples themselves stay dropped, so pacing
    /// never spins while the latch is pending.
    #[test]
    fn statehash_repeated_far_future_samples_pend_one_resync_not_spin() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(10, 40, 1_000, 10),
            ScheduleAcceptance::Accepted
        );
        // Peer pinned at the prediction limit (schedule 10 + one interval).
        for (clock_frame, streak) in [(100, 1), (125, 2)] {
            assert_eq!(
                timing.accept_schedule(clock_frame, 0, 2_000, 35),
                ScheduleAcceptance::RejectedFarFuture
            );
            assert_eq!(timing.far_future_rejections(), streak);
            assert!(
                !timing.host_ahead_resync_pending(),
                "rejection {streak} must not pend a resync yet"
            );
        }
        assert_eq!(
            timing.accept_schedule(150, 0, 3_000, 35),
            ScheduleAcceptance::RejectedFarFuture
        );
        assert!(timing.host_ahead_resync_pending());
        // Further racing samples stay dropped and latched — one resync per
        // recovery, never one per sample — and pacing still refuses to
        // extrapolate past the limit instead of spinning.
        assert_eq!(
            timing.accept_schedule(175, 0, 4_000, 35),
            ScheduleAcceptance::RejectedFarFuture
        );
        assert!(timing.host_ahead_resync_pending());
        assert_eq!(timing.schedule_frame(), Some(10));
        assert_eq!(timing.deadline_ms(10), Some(1_040));
        assert!(timing.prediction_limit_reached(35));
        assert_eq!(timing.pacing_deadline_ms(35, 4_000), Some(4_040));
        // A host that stops racing and comes back inside the window clears
        // the latch on acceptance — no stale resync fires afterwards.
        assert_eq!(
            timing.accept_schedule(40, 20, 5_000, 35),
            ScheduleAcceptance::Accepted
        );
        assert!(!timing.host_ahead_resync_pending());
        assert_eq!(timing.far_future_rejections(), 0);
        // And a schedule clear (the disconnect/adoption generation boundary
        // the resync itself drives) clears a latched request too.
        for clock_frame in [100, 125, 150] {
            assert_eq!(
                timing.accept_schedule(clock_frame, 0, 6_000, 40),
                ScheduleAcceptance::RejectedFarFuture
            );
        }
        assert!(timing.host_ahead_resync_pending());
        timing.clear_schedule();
        assert!(!timing.host_ahead_resync_pending());
        assert_eq!(timing.far_future_rejections(), 0);
        assert_eq!(timing.schedule_frame(), None);
    }

    #[test]
    fn statehash_huge_delay_rejected_not_paused_forever() {
        let mut timing = MultiplayerTiming::default();
        assert_eq!(
            timing.accept_schedule(25, 40, 1_000, 25),
            ScheduleAcceptance::Accepted
        );
        // ms_until_next_frame = u32::MAX stored raw would pause the peer in
        // Running for ~49 days with no watchdog on the host clock.
        assert_eq!(
            timing.accept_schedule(50, u32::MAX, 2_000, 50),
            ScheduleAcceptance::RejectedImplausibleDelay
        );
        assert_eq!(timing.schedule_frame(), Some(25));
        assert_eq!(timing.deadline_ms(25), Some(1_040));
        assert_eq!(timing.pacing_deadline_ms(50, 2_000), Some(2_040));
        // An implausible-delay rejection is not far-future evidence: it does
        // not feed the resync latch.
        assert_eq!(timing.far_future_rejections(), 0);
        assert!(!timing.host_ahead_resync_pending());
    }

    #[test]
    fn statehash_honest_samples_still_accepted() {
        let mut timing = MultiplayerTiming::default();
        // Normal cadence: host and peer on the same frame, one frame of delay.
        assert_eq!(
            timing.accept_schedule(100, 40, 1_000, 100),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(100), Some(1_040));
        // Window edges are inclusive: exactly one publication interval ahead
        // of local, with the slow-motion delay ceiling.
        assert_eq!(
            timing.accept_schedule(
                100 + MAX_HOST_CLOCK_FRAMES_AHEAD,
                MAX_MS_UNTIL_NEXT_FRAME,
                2_000,
                100
            ),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(
            timing.deadline_ms(125),
            Some(2_000 + i64::from(MAX_MS_UNTIL_NEXT_FRAME))
        );
        // One frame beyond the future window is dropped, last good retained.
        // A single such rejection is transient evidence only: no resync is
        // pended, and the acceptance below resets the streak.
        assert_eq!(
            timing.accept_schedule(126, 0, 3_000, 100),
            ScheduleAcceptance::RejectedFarFuture
        );
        assert_eq!(timing.far_future_rejections(), 1);
        assert!(!timing.host_ahead_resync_pending());
        assert_eq!(timing.schedule_frame(), Some(125));
        assert_eq!(timing.deadline_ms(125), Some(2_400));
        // The same frame is admitted once the local cursor reaches it.
        assert_eq!(
            timing.accept_schedule(126, 40, 3_000, 101),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.far_future_rejections(), 0);
        assert_eq!(timing.deadline_ms(126), Some(3_040));
        // One millisecond beyond the delay ceiling is dropped.
        assert_eq!(
            timing.accept_schedule(126, MAX_MS_UNTIL_NEXT_FRAME + 1, 4_000, 101),
            ScheduleAcceptance::RejectedImplausibleDelay
        );
        assert_eq!(timing.schedule_frame(), Some(126));
        assert_eq!(timing.deadline_ms(126), Some(3_040));
        // A host resumed behind the predicted peer (frame behind local) is
        // the ordinary delayed-clock case and stays accepted.
        assert_eq!(
            timing.accept_schedule(126, 0, 5_000, 200),
            ScheduleAcceptance::Accepted
        );
        assert_eq!(timing.deadline_ms(126), Some(5_000));
    }

    #[test]
    fn abandoned_host_frame_cannot_publish_stale_hash() {
        let mut timing = MultiplayerTiming::default();
        timing.sample_hash(25, || 1);
        timing.begin_host_frame();
        assert_eq!(timing.take_publication(), None);
        timing.sample_hash(25, || panic!("same boundary was already sampled"));
        timing.sample_hash(50, || 2);
        assert_eq!(
            timing.take_publication(),
            Some(StateHashSample { frame: 50, hash: 2 })
        );
    }
}
