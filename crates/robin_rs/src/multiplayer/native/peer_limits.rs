//! Bounds and budgets for one admitted peer's traffic.
//!
//! Policy, recorded once here and applied by the server:
//!
//! - A peer's writer queue is bounded by [`PEER_WRITER_QUEUE_FRAMES`] frames
//!   and [`PEER_WRITER_QUEUE_BYTES`] bytes. On overflow the peer that
//!   overflowed is evicted (writer detached, connection closed) and recovers
//!   through the existing snapshot reconnect; the host and every other peer
//!   keep running. Diagnostic traffic for that peer is dropped instead of
//!   evicting it.
//! - A peer's inbound traffic is charged to a per-seat token bucket
//!   ([`PEER_MESSAGE_BUDGET`] messages and [`PEER_BYTE_BUDGET`] bytes per
//!   [`PEER_BUDGET_WINDOW_MS`]). Exceeding it ends that peer's reader and
//!   releases its seat; the host continues.
//! - At most [`MAX_INPUTS_PER_SEAT_FRAME`] gameplay inputs from one seat are
//!   admitted for one target frame ([`MAX_TRACKED_INPUT_FRAMES`] exact frames
//!   are tracked, oldest evicted first).
//!
//! The host's own event path never blocks on, and never fails because of, a
//! peer's queue.

use crate::multiplayer::PeerLimit;
use robin_engine::multiplayer::{NetMsg, SnapshotTransitionPayload};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

/// Frames one peer's writer may hold before the overflow policy fires.
pub(super) const PEER_WRITER_QUEUE_FRAMES: usize = 256;
/// Bytes one peer's writer may hold. Must admit one full snapshot plus a
/// pending transition payload plus the opening/recovery controls queued with
/// them: a peer can be sent both its initial snapshot and a Prepare.
pub(super) const PEER_WRITER_QUEUE_BYTES: usize =
    2 * robin_engine::multiplayer::MAX_SNAPSHOT_FRAME_BYTES + 4 * 1024 * 1024;
/// Inbound token bucket, per seat, refilled over [`PEER_BUDGET_WINDOW_MS`].
pub(super) const PEER_MESSAGE_BUDGET: u64 = 120;
pub(super) const PEER_BYTE_BUDGET: u64 = 2 * 1024 * 1024;
pub(super) const PEER_BUDGET_WINDOW_MS: u64 = 1_000;
/// Gameplay inputs one seat may schedule at one target frame.
pub(super) const MAX_INPUTS_PER_SEAT_FRAME: u8 = 8;
/// Exact target frames tracked for the per-frame cap (oldest evicted first).
pub(super) const MAX_TRACKED_INPUT_FRAMES: usize = 32;
/// Concurrent campaign accept tasks: every admitted peer plus join/reconnect
/// overlap. One peer task holds its permit for the whole connection.
pub(super) const MAX_CONCURRENT_PEER_TASKS: usize =
    crate::multiplayer::MAX_MULTIPLAYER_PLAYERS as usize + 2;

/// Application close codes; the client treats them like any transport drop
/// (reconnect), and the log keeps the reason.
pub(super) const CLOSE_PEER_OVERFLOW: u32 = 0x524F; // "RO"
pub(super) const CLOSE_PEER_BUDGET: u32 = 0x5242; // "RB"

const _: () =
    assert!(PEER_WRITER_QUEUE_BYTES > 2 * robin_engine::multiplayer::MAX_SNAPSHOT_FRAME_BYTES);
const _: () = assert!(PEER_WRITER_QUEUE_BYTES <= u32::MAX as usize);

/// One queued frame plus the byte permits it holds until it is written.
pub(super) struct QueuedFrame {
    pub(super) msg: NetMsg,
    _bytes: OwnedSemaphorePermit,
}

/// The server's handle to one peer generation's writer queue. The seat and
/// generation stamp what an overflow evicts: a successor generation's writer
/// is never touched by a stale queue's failure.
#[derive(Clone)]
pub(super) struct PeerWriter {
    seat: u8,
    generation: u64,
    tx: mpsc::Sender<QueuedFrame>,
    bytes: Arc<Semaphore>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeerSendCause {
    Full,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PeerSendError {
    pub(super) seat: u8,
    pub(super) generation: u64,
    pub(super) cause: PeerSendCause,
}

impl PeerWriter {
    pub(super) fn new(
        seat: u8,
        generation: u64,
        tx: mpsc::Sender<QueuedFrame>,
        bytes: Arc<Semaphore>,
    ) -> Self {
        Self {
            seat,
            generation,
            tx,
            bytes,
        }
    }

    /// Queue one frame if both the frame and byte budgets admit it. The byte
    /// permit travels with the frame and is released only after it is written.
    pub(super) fn try_send(&self, msg: NetMsg) -> Result<(), PeerSendError> {
        let size = u32::try_from(queued_net_msg_bytes(&msg))
            .expect("a queued multiplayer frame fits the u32 byte budget");
        let error = |cause| PeerSendError {
            seat: self.seat,
            generation: self.generation,
            cause,
        };
        let bytes = match Arc::clone(&self.bytes).try_acquire_many_owned(size) {
            Ok(permit) => permit,
            Err(_) => return Err(error(PeerSendCause::Full)),
        };
        match self.tx.try_send(QueuedFrame { msg, _bytes: bytes }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(frame)) => {
                drop(frame);
                Err(error(PeerSendCause::Full))
            }
            Err(mpsc::error::TrySendError::Closed(frame)) => {
                drop(frame);
                Err(error(PeerSendCause::Closed))
            }
        }
    }
}

/// Bytes one queued frame reserves from its writer's budget. Snapshots are
/// measured by their payload (encoding them again would copy the whole state);
/// every other frame by its exact wire encoding.
pub(super) fn queued_net_msg_bytes(msg: &NetMsg) -> usize {
    let bytes = match msg {
        NetMsg::InitialSnapshot { engine_bytes, .. } => engine_bytes.len(),
        NetMsg::PrepareSnapshotTransition { payload, .. } => match payload {
            SnapshotTransitionPayload::Save { save_bytes, .. } => save_bytes.len(),
            SnapshotTransitionPayload::CampaignExit { engine_bytes, .. } => engine_bytes.len(),
        },
        _ => crate::multiplayer::encode_msg(msg).len(),
    };
    bytes.max(1)
}

/// One seat's inbound token bucket and per-frame input tally.
#[derive(Debug)]
pub(super) struct PeerBudget {
    messages: u64,
    bytes: u64,
    last_refill_ms: u64,
    inputs: BTreeMap<u32, u8>,
}

impl PeerBudget {
    /// A full bucket. It starts at capacity, so the refill anchor only matters
    /// after the first charge, which sets it to the real monotonic clock.
    pub(super) fn full() -> Self {
        Self {
            messages: PEER_MESSAGE_BUDGET,
            bytes: PEER_BYTE_BUDGET,
            last_refill_ms: 0,
            inputs: BTreeMap::new(),
        }
    }

    /// Charge one inbound frame of `wire_bytes`, refilling first. Refill is
    /// proportional to elapsed monotonic time and never exceeds one window's
    /// budget, so idle time cannot bank a larger burst.
    pub(super) fn charge(&mut self, now_ms: u64, wire_bytes: u64) -> Result<(), PeerLimit> {
        self.refill(now_ms);
        if self.messages == 0 {
            return Err(PeerLimit::Messages);
        }
        if wire_bytes > self.bytes {
            return Err(PeerLimit::Bytes);
        }
        self.messages -= 1;
        self.bytes -= wire_bytes;
        Ok(())
    }

    /// Charge one gameplay input to its target frame.
    pub(super) fn charge_input(&mut self, frame: u32) -> Result<(), PeerLimit> {
        if !self.inputs.contains_key(&frame)
            && self.inputs.len() == MAX_TRACKED_INPUT_FRAMES
            && let Some(oldest) = self.inputs.keys().next().copied()
        {
            self.inputs.remove(&oldest);
        }
        let count = self.inputs.entry(frame).or_insert(0);
        if *count >= MAX_INPUTS_PER_SEAT_FRAME {
            return Err(PeerLimit::InputsPerFrame);
        }
        *count += 1;
        Ok(())
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_refill_ms);
        if elapsed == 0 {
            return;
        }
        self.messages = self
            .messages
            .saturating_add(elapsed.saturating_mul(PEER_MESSAGE_BUDGET) / PEER_BUDGET_WINDOW_MS)
            .min(PEER_MESSAGE_BUDGET);
        self.bytes = self
            .bytes
            .saturating_add(elapsed.saturating_mul(PEER_BYTE_BUDGET) / PEER_BUDGET_WINDOW_MS)
            .min(PEER_BYTE_BUDGET);
        self.last_refill_ms = now_ms;
    }
}

#[cfg(test)]
pub(super) fn test_writer(
    seat: u8,
    generation: u64,
    frames: usize,
    bytes: usize,
) -> (PeerWriter, mpsc::Receiver<QueuedFrame>) {
    let (tx, rx) = mpsc::channel(frames);
    (
        PeerWriter::new(seat, generation, tx, Arc::new(Semaphore::new(bytes))),
        rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_writer_enforces_frame_cap() {
        let (writer, _receiver) = test_writer(3, 9, 1, 1024 * 1024);
        writer.try_send(NetMsg::Note("first".into())).unwrap();
        let error = writer.try_send(NetMsg::Note("second".into())).unwrap_err();
        assert_eq!(error.seat, 3);
        assert_eq!(error.generation, 9);
        assert_eq!(error.cause, PeerSendCause::Full);
    }

    #[test]
    fn peer_writer_enforces_byte_cap() {
        let message = NetMsg::Note("0123456789abcdef".into());
        let size = queued_net_msg_bytes(&message);
        let (writer, _receiver) = test_writer(1, 1, 8, size);
        writer.try_send(message.clone()).unwrap();
        assert_eq!(
            writer.try_send(message).unwrap_err().cause,
            PeerSendCause::Full
        );
    }

    #[test]
    fn peer_writer_releases_byte_permits_after_delivery() {
        let message = NetMsg::Note("a fairly long diagnostic note".into());
        let size = queued_net_msg_bytes(&message);
        let (writer, mut receiver) = test_writer(1, 1, 8, size);
        writer.try_send(message.clone()).unwrap();
        assert_eq!(
            writer.try_send(message.clone()).unwrap_err().cause,
            PeerSendCause::Full
        );
        drop(receiver.try_recv().unwrap());
        writer.try_send(message).unwrap();
    }

    #[test]
    fn peer_writer_reports_a_closed_queue() {
        let (writer, receiver) = test_writer(2, 4, 8, 1024);
        drop(receiver);
        assert_eq!(
            writer.try_send(NetMsg::Note("x".into())).unwrap_err().cause,
            PeerSendCause::Closed
        );
    }

    #[test]
    fn peer_budget_is_a_pure_token_bucket() {
        let mut budget = PeerBudget::full();
        for _ in 0..PEER_MESSAGE_BUDGET {
            budget.charge(0, 0).unwrap();
        }
        assert_eq!(budget.charge(0, 0), Err(PeerLimit::Messages));
        // One window refills exactly one budget, and idle time never banks
        // more than that.
        for _ in 0..PEER_MESSAGE_BUDGET {
            budget.charge(PEER_BUDGET_WINDOW_MS, 0).unwrap();
        }
        assert_eq!(
            budget.charge(PEER_BUDGET_WINDOW_MS, 0),
            Err(PeerLimit::Messages)
        );
        for _ in 0..PEER_MESSAGE_BUDGET {
            budget.charge(PEER_BUDGET_WINDOW_MS * 100, 0).unwrap();
        }
        assert_eq!(
            budget.charge(PEER_BUDGET_WINDOW_MS * 100, 0),
            Err(PeerLimit::Messages)
        );

        let mut budget = PeerBudget::full();
        let half = PEER_BYTE_BUDGET / 2 + 1;
        budget.charge(0, half).unwrap();
        assert_eq!(budget.charge(0, half), Err(PeerLimit::Bytes));
        budget.charge(PEER_BUDGET_WINDOW_MS, half).unwrap();
    }

    #[test]
    fn peer_budget_tracks_inputs_per_target_frame() {
        let mut budget = PeerBudget::full();
        for _ in 0..MAX_INPUTS_PER_SEAT_FRAME {
            budget.charge_input(1000).unwrap();
        }
        assert_eq!(budget.charge_input(1000), Err(PeerLimit::InputsPerFrame));
        // The cap is per frame, not per seat.
        budget.charge_input(1001).unwrap();
        // Oldest frames are evicted once the tracked window is exceeded.
        for frame in 1002..1002 + MAX_TRACKED_INPUT_FRAMES as u32 {
            budget.charge_input(frame).unwrap();
        }
        budget.charge_input(1000).unwrap();
    }
}
