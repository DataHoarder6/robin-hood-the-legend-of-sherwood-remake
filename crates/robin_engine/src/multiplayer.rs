//! Multiplayer wire-format types and channel plumbing.
//!
//! This module defines the platform-pure layer of multiplayer
//! infrastructure: the wire-format enums (`NetMsg`, `NetEvent`,
//! `NetOutbound`), the cross-thread channel bundle (`NetChannels`), and
//! the protocol constants. The actual iroh transport (native
//! QUIC/direct/relay, browser relay-over-WebSocket) lives in
//! `robin_rs::multiplayer::{native, wasm}` and feeds events into these channels.
//!
//! `EngineManager` (this crate) owns a `NetChannels` and uses it to
//! route locally-sourced player commands over the wire and drain
//! peer-sourced inputs back into the engine at the correct frames.

#[path = "multiplayer/modal_session.rs"]
mod modal_session;
use modal_session::ModalSyncState;
pub use modal_session::{ModalEffectAdmission, ModalPublication, ModalRecoveryState};

#[path = "multiplayer/coop_pause.rs"]
mod coop_pause;
pub use coop_pause::{CoopPauseBarrier, PauseBarrierOutcome};

use crate::engine::Engine;
use crate::player_command::{DialogResult, ModalKind, PlayerCommand, PlayerId, PlayerInput};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

/// Cross-thread snapshot of the local game loop's current sim frame.
///
/// Updated by the game loop at the top of every tick (just after
/// rewind/auto-replay accounting).  Read by the server's broadcast
/// pump and per-peer reader threads to stamp `BroadcastInput` with a
/// fresh `target_frame` so every peer applies the input at the same
/// frame.  An `Arc<AtomicU32>` is the simplest thread-safe handoff —
/// the rate is one update per tick (25 Hz) and reads happen at most
/// per inbound input frame.
pub type FrameCursor = Arc<AtomicU32>;

/// One authoritative initial-state snapshot offered by the host to joining
/// peers: the exact encoded bytes plus the sender's deterministic state hash
/// of the state they encode.
#[derive(Clone, Debug)]
pub struct InitialSnapshotData {
    pub frame: u32,
    pub state_hash: u64,
    pub engine_bytes: Vec<u8>,
}

/// Shared initial-state snapshot offered by the host to joining peers.
///
/// Encoding once at publication time guarantees that every peer admitted at
/// this boundary receives byte-identical authoritative state.
pub type InitialSnapshot = Arc<Mutex<Option<InitialSnapshotData>>>;

/// Make a new [`FrameCursor`] starting at frame 0.
pub fn new_frame_cursor() -> FrameCursor {
    Arc::new(AtomicU32::new(0))
}

/// Number of frames of "input delay" the server adds when stamping
/// peer inputs with a target frame.  At 25 Hz this is ~80 ms.  The rollback path picks
/// up the slack on slower links by rewinding when an input arrives
/// late.  Tuneable; mirrors the `MAX_INPUT_DELAY` constant in classic
/// GGPO-style netcode.
pub const INPUT_DELAY_FRAMES: u32 = 2;

pub use robin_run_types::NET_PROTOCOL_VERSION;

/// Maximum bytes in one resumable full-mod transfer chunk. The outer native
/// transport frame has a larger bound for engine snapshots, so content must
/// enforce this dedicated limit before allocating/staging it.
pub const DISTRIBUTED_MOD_CHUNK_LIMIT: usize = 1024 * 1024;

/// Bounded, non-executable description sent before any host content bytes.
/// The authenticated distributor id comes from the iroh connection itself;
/// `host_endpoint_id` is copied here only so consent UI can display and audit
/// it. Trust authority is the exact full-mod/package hash pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct DistributedModOffer {
    pub schema_version: u32,
    pub full_mod_sha256: [u8; 32],
    pub spellforge_package_sha256: Option<[u8; 32]>,
    pub spellforge_vm_abi: Option<String>,
    pub encoded_bytes: u64,
    pub mission_basename: String,
    pub mission_rhm_entry: String,
    pub map_filename: String,
    pub title: String,
    pub claimed_author: String,
    pub version: String,
    pub source_url: String,
    pub license: String,
    pub host_endpoint_id: String,
}

impl DistributedModOffer {
    pub const TEXT_BYTE_LIMIT: usize = 4 * 1024;
    pub const AUTHENTICATED_HOST_ID_BYTE_LIMIT: usize = 64;
    pub const ENCODED_BYTE_LIMIT: u64 = 130 * 1024 * 1024;

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "unsupported distributed-mod offer schema {}; expected 1",
                self.schema_version
            ));
        }
        if self.encoded_bytes == 0 || self.encoded_bytes > Self::ENCODED_BYTE_LIMIT {
            return Err(format!(
                "distributed-mod offer declares {} bytes; expected 1..={}",
                self.encoded_bytes,
                Self::ENCODED_BYTE_LIMIT
            ));
        }
        for (label, value) in [
            ("mission basename", &self.mission_basename),
            ("mission RHM entry", &self.mission_rhm_entry),
            ("map filename", &self.map_filename),
            ("title", &self.title),
            ("claimed author", &self.claimed_author),
            ("version", &self.version),
            ("source URL", &self.source_url),
            ("license", &self.license),
        ] {
            validate_safe_display_text(
                &format!("distributed-mod {label}"),
                value,
                Self::TEXT_BYTE_LIMIT,
            )?;
        }
        validate_safe_display_text(
            "distributed-mod host endpoint id",
            &self.host_endpoint_id,
            Self::AUTHENTICATED_HOST_ID_BYTE_LIMIT,
        )?;
        if let Some(vm_abi) = &self.spellforge_vm_abi {
            validate_safe_display_text(
                "distributed-mod Spellforge VM ABI",
                vm_abi,
                Self::TEXT_BYTE_LIMIT,
            )?;
        }
        if self.spellforge_package_sha256.is_some() != self.spellforge_vm_abi.is_some() {
            return Err(
                "distributed-mod package hash and VM ABI must be present together".to_owned(),
            );
        }
        if self.mission_basename.contains(['/', '\\']) {
            return Err("distributed-mod mission basename is not one path component".to_owned());
        }
        Ok(())
    }
}

/// Validate untrusted text before it is rendered at a security or identity
/// boundary.
///
/// Unicode bidirectional controls and invisible formatting marks are not
/// classified as control characters by [`char::is_control`], but allowing them
/// would let metadata visually reorder or hide the hash and labels beside it.
pub fn validate_safe_display_text(
    label: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.trim() != value {
        return Err(format!(
            "{label} must not have leading or trailing whitespace"
        ));
    }
    if value.len() > max_bytes {
        return Err(format!(
            "{label} is {} bytes; limit is {max_bytes}",
            value.len()
        ));
    }
    if value.chars().any(is_unsafe_display_character) {
        return Err(format!(
            "{label} contains control, bidirectional, or invisible formatting characters"
        ));
    }
    Ok(())
}

pub use robin_util::display_text::is_unsafe_display_character;

/// Preserve a diagnostic's actual text while making every invisible/control
/// character explicit and enforcing a UTF-8 byte ceiling. This is for
/// protocol-visible errors, not identity fields: unsafe characters are shown
/// as their Unicode escape instead of silently dropping the evidence.
pub fn bounded_safe_diagnostic(value: &str, max_bytes: usize) -> String {
    const FALLBACK: &str = "diagnostic unavailable";
    const ELLIPSIS: &str = "…";
    assert!(
        max_bytes >= ELLIPSIS.len(),
        "diagnostic byte limit must fit an ellipsis"
    );

    let trimmed = value.trim();
    let source = if trimmed.is_empty() {
        FALLBACK
    } else {
        trimmed
    };
    let mut sanitized = String::with_capacity(source.len().min(max_bytes));
    for character in source.chars() {
        if is_unsafe_display_character(character) {
            sanitized.extend(character.escape_unicode());
        } else {
            sanitized.push(character);
        }
    }
    if sanitized.len() <= max_bytes {
        return sanitized;
    }

    let mut end = max_bytes - ELLIPSIS.len();
    while !sanitized.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = sanitized[..end].trim_end().to_owned();
    bounded.push_str(ELLIPSIS);
    debug_assert!(bounded.len() <= max_bytes);
    bounded
}

/// Default TCP port for the multiplayer server.
pub const DEFAULT_PORT: u16 = 7878;

/// Frame cadence at which the host samples its engine state hash and
/// broadcasts it for clients to verify against.  Matches the replay
/// recorder's `frame % 25 == 0` cadence (one hash per simulated
/// second at 25 Hz) so the same sampling point is reused.
pub const STATE_HASH_INTERVAL: u32 = 25;

/// Unpredictable identity for one host process's multiplayer campaign session.
///
/// Modal traffic carries this value so a delayed packet from an earlier host
/// lifecycle can never resolve a UI surface in a replacement session.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct MultiplayerSessionId(pub [u8; 32]);

/// Stable identity for a host-authored outer-mission transition.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct SnapshotTransitionId {
    pub session_id: MultiplayerSessionId,
    pub sequence: u64,
}

/// Exact authoritative state retained by every participant before a
/// host-authored outer-mission transition is committed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub enum SnapshotTransitionPayload {
    Save {
        mission_id: u32,
        save_bytes: Vec<u8>,
        /// The sender's `robin_engine::replay::state_hash` of the engine these
        /// bytes represent (the engine inside the save).
        state_hash: u64,
    },
    CampaignExit {
        exit_code: crate::game_operation::GameCode,
        engine_bytes: Vec<u8>,
        /// The sender's `robin_engine::replay::state_hash` of the engine these
        /// bytes represent.
        state_hash: u64,
    },
}

/// Base budget for a host-authored transition commit.
pub const TRANSITION_COMMIT_MS: u64 = 60_000;
/// Payload transfer allowance added on top of the base commit budget.
pub const TRANSITION_PAYLOAD_BYTES_PER_SECOND: u64 = 64 * 1024;

impl SnapshotTransitionPayload {
    pub fn payload_bytes(&self) -> u64 {
        match self {
            Self::Save { save_bytes, .. } => save_bytes.len() as u64,
            Self::CampaignExit { engine_bytes, .. } => engine_bytes.len() as u64,
        }
    }

    /// Total time a transition may stay prepared before it must fail the
    /// session instead of being discovered by a later admission budget.
    ///
    /// The base budget covers round trips and validation; the payload term
    /// covers the bytes a peer must receive, validate and retain before it can
    /// acknowledge. The host enforces this as its eviction deadline and a peer
    /// enforces the same number on the transition it prepared, so both ends of
    /// one barrier expire together.
    pub fn budget(&self) -> std::time::Duration {
        transition_budget(self.payload_bytes())
    }
}

/// The acknowledge-and-commit budget for a transition carrying `wire_bytes`.
pub fn transition_budget(wire_bytes: u64) -> std::time::Duration {
    std::time::Duration::from_millis(
        TRANSITION_COMMIT_MS
            + wire_bytes.saturating_mul(1000) / TRANSITION_PAYLOAD_BYTES_PER_SECOND,
    )
}

/// Stable identity for one occurrence of a multiplayer modal.
///
/// `opened_frame` identifies the authoritative timeline boundary at which the
/// modal effect was admitted, independently of when its widget is drawn. `occurrence` distinguishes repeated instances of the same
/// [`ModalKind`], including repeated unkeyed Sherwood reports.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct ModalInstanceId {
    pub session_id: MultiplayerSessionId,
    pub opened_frame: u32,
    pub occurrence: u64,
}

/// Client request retained for host presentation. Requests are advisory and
/// never resolve a modal without a later [`NetMsg::ModalDecision`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisibleModalRequest {
    pub from: PlayerId,
    pub instance: ModalInstanceId,
    pub kind: ModalKind,
    pub result: DialogResult,
    pub requested_frame: u32,
}

/// Browser-only durable seat claim. The IndexedDB-held private key signs a
/// session/host/ephemeral-transport binding; only the public key and signature
/// cross the wire. Native clients rely directly on iroh's durable endpoint id.
#[derive(Clone, Debug, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct BrowserPeerAuth {
    pub join_code: String,
    pub durable_public_key: [u8; 32],
    pub signature: Vec<u8>,
}

pub const MAX_DISPLAY_NAME_BYTES: usize = 256;
pub const MAX_DISPLAY_NAME_CHARS: usize = 64;
pub const MAX_MISSION_ID_BYTES: usize = 256;
pub const MAX_JOIN_CODE_BYTES: usize = 16 * 1024;
pub const MAX_NOTE_BYTES: usize = 4 * 1024;
pub const MAX_REJECT_REASON_BYTES: usize = 1024;
pub const MAX_SNAPSHOT_FRAME_BYTES: usize = 128 * 1024 * 1024;
/// Events a nested modal loop may defer back to the main drain.
pub const MAX_DEFERRED_EVENTS: usize = 256;
/// Events the transport may queue for the game loop before the producer must
/// apply its policy. Byte-wise, the large payloads are additionally bounded by
/// [`MAX_QUEUED_EVENT_BYTES`]: the count alone would allow 256 x 128 MiB.
pub const MAX_INCOMING_EVENTS: usize = 256;
/// Commands the game loop may queue for the transport bridge. This side is
/// produced by the local game loop, not by a peer: its worst case is 128 host
/// commands, each carrying at most one snapshot payload, which is the host's
/// own memory. Peer-driven payloads are the incoming side, byte-bounded by
/// [`MAX_QUEUED_EVENT_BYTES`].
pub const MAX_OUTGOING_COMMANDS: usize = 128;

/// Largest payload bytes one event channel may hold at once: two snapshot
/// payloads (an initial snapshot and a pending transition) plus slack for a
/// content chunk. Small events are covered by the count bound.
pub const MAX_QUEUED_EVENT_BYTES: usize =
    2 * MAX_SNAPSHOT_FRAME_BYTES + DISTRIBUTED_MOD_CHUNK_LIMIT;

/// Byte budget shared by the two ends of one event channel.
#[derive(Debug)]
pub struct EventByteBudget {
    queued: AtomicUsize,
    limit: usize,
}

impl EventByteBudget {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            queued: AtomicUsize::new(0),
            limit,
        })
    }

    /// Reserve `bytes`; `false` when the channel's byte budget is exhausted.
    pub fn try_reserve(&self, bytes: usize) -> bool {
        let mut queued = self.queued.load(Ordering::Relaxed);
        loop {
            let Some(next) = queued.checked_add(bytes).filter(|next| *next <= self.limit) else {
                return false;
            };
            match self.queued.compare_exchange_weak(
                queued,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => queued = actual,
            }
        }
    }

    /// Return a reservation made by [`Self::try_reserve`].
    pub fn release(&self, bytes: usize) {
        if bytes > 0 {
            self.queued.fetch_sub(bytes, Ordering::AcqRel);
        }
    }
}

/// Bytes one event occupies in the channel's byte budget. Only payloads that
/// can be large are charged; everything else is covered by the count bound.
pub fn net_event_bytes(event: &NetEvent) -> usize {
    match event {
        NetEvent::InitialSnapshot { engine_bytes, .. } => engine_bytes.len(),
        NetEvent::PrepareSnapshotTransition { payload, .. } => {
            usize::try_from(payload.payload_bytes())
                .expect("a snapshot payload fits in usize on every supported target")
        }
        NetEvent::ContentChunk(chunk) => chunk.bytes.len(),
        _ => 0,
    }
}

/// The transport end of the event channel. Bounded by count and by the bytes
/// of large payloads: a producer that finds it full applies its policy instead
/// of growing the host's memory.
#[derive(Clone)]
pub struct NetEventSender {
    tx: SyncSender<NetEvent>,
    bytes: Arc<EventByteBudget>,
}

impl NetEventSender {
    /// Wrap a raw sender with its own byte budget. Only the [`NetChannels`]
    /// that owns the matching receiver releases that budget; a raw test
    /// channel should carry only small events.
    pub fn new(tx: SyncSender<NetEvent>) -> Self {
        Self {
            tx,
            bytes: EventByteBudget::new(MAX_QUEUED_EVENT_BYTES),
        }
    }

    fn with_budget(tx: SyncSender<NetEvent>, bytes: Arc<EventByteBudget>) -> Self {
        Self { tx, bytes }
    }

    /// Send one event, waiting for both the count and the byte budget.
    pub fn send(&self, event: NetEvent) -> Result<(), std::sync::mpsc::SendError<NetEvent>> {
        let mut event = event;
        loop {
            match self.try_send(event) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned)) => {
                    event = returned;
                    std::thread::yield_now();
                }
                Err(TrySendError::Disconnected(returned)) => {
                    return Err(std::sync::mpsc::SendError(returned));
                }
            }
        }
    }

    pub fn try_send(&self, event: NetEvent) -> Result<(), TrySendError<NetEvent>> {
        let bytes = net_event_bytes(&event);
        if !self.bytes.try_reserve(bytes) {
            return Err(TrySendError::Full(event));
        }
        match self.tx.try_send(event) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.bytes.release(bytes);
                Err(error)
            }
        }
    }
}

/// The transport end of the command channel.
pub type NetOutboundSender = SyncSender<NetOutbound>;

/// A deferral batch larger than the remaining deferred-queue capacity. The
/// batch is refused whole, so no event is silently lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferredQueueFull {
    pub queued: usize,
    pub requested: usize,
}

impl std::fmt::Display for DeferredQueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "deferred event queue holds {} of {} events in this batch",
            self.queued, self.requested
        )
    }
}

impl std::error::Error for DeferredQueueFull {}

pub fn validate_display_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name.trim() != name
        || name.len() > MAX_DISPLAY_NAME_BYTES
        || name.chars().count() > MAX_DISPLAY_NAME_CHARS
        || name.chars().any(is_unsafe_display_character)
    {
        return Err(
            "multiplayer display name must contain 1..=64 safe, unpadded characters and at most 256 UTF-8 bytes",
        );
    }
    Ok(())
}

pub fn validate_mission_id(mission_id: &str) -> Result<(), &'static str> {
    if mission_id.is_empty()
        || mission_id.trim() != mission_id
        || mission_id.len() > MAX_MISSION_ID_BYTES
        || mission_id.contains(['/', '\\'])
        || mission_id == "."
        || mission_id == ".."
        || !mission_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("multiplayer mission id must be a safe 1..=256 byte basename");
    }
    Ok(())
}

/// Exact byte string signed by the browser's non-extractable durable key.
pub fn browser_seat_proof_message(
    session_id: [u8; 32],
    host_endpoint_id: [u8; 32],
    transport_endpoint_id: [u8; 32],
) -> Vec<u8> {
    const DOMAIN: &[u8] = b"robinhood/browser-seat-proof/v1\0";
    let mut message = Vec::with_capacity(DOMAIN.len() + 96);
    message.extend_from_slice(DOMAIN);
    message.extend_from_slice(&session_id);
    message.extend_from_slice(&host_endpoint_id);
    message.extend_from_slice(&transport_endpoint_id);
    message
}

// ── Shared payloads ──────────────────────────────────────────────────
//
// Payload structs shared by `NetMsg`, `NetEvent` and `NetOutbound`. A
// newtype variant wrapping one of these structs has exactly the same bitcode
// bytes and serde representation as the former inline struct variant with
// the same fields in the same order (pinned by
// `shared_payload_variants_keep_golden_wire_bytes`). Field order is wire
// format: never reorder.

/// Client → server: explicit acceptance of this immutable hash and the
/// durable byte prefix already present locally. Reconnect repeats this
/// request with the new exact prefix, making the transfer resumable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ContentRequest {
    pub full_mod_sha256: [u8; 32],
    pub resume_offset: u64,
}

/// Client → server: explicit refusal. There is no unsafe vanilla/SCB
/// fallback; the server closes this peer's admission path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ContentReject {
    pub full_mod_sha256: [u8; 32],
    pub reason: String,
}

/// Server → client: one bounded sequential segment of canonical package
/// bytes. QUIC provides reliability; offsets provide durable resumption.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ContentChunk {
    pub full_mod_sha256: [u8; 32],
    pub offset: u64,
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

/// Deterministic engine state hash and/or host clock sample at the start of
/// `frame` (pre-tick), broadcast every [`STATE_HASH_INTERVAL`] frames.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct StateHashReport {
    pub frame: u32,
    pub hash: Option<u64>,
    pub clock_frame: Option<u32>,
    pub ms_until_next_frame: Option<u32>,
}

/// Client → server: a visible request for the host to choose this result.
/// Shared story modals count it as an acknowledgement; only a host decision
/// dismisses the modal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ModalProposal {
    pub instance: ModalInstanceId,
    pub kind: ModalKind,
    pub result: DialogResult,
    pub requested_frame: u32,
}

/// Server → clients: the sole authoritative result for one exact modal
/// occurrence. `decision_frame` is the host timeline frame on which the
/// decision was made and recorded.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ModalDecision {
    pub instance: ModalInstanceId,
    pub kind: ModalKind,
    pub result: DialogResult,
    pub decision_frame: u32,
}

/// Host-authoritative cooperative pause decision.
///
/// `frame` is the exact host simulation frame at which the toggle takes
/// effect. `decision_id` is a host-local monotonic nonce that keeps two
/// toggles distinct even across reconnects, so a replayed or duplicated decision
/// cannot halt a session twice. Only the host may author this; every seat
/// applies it at `frame` and gates through the engine's simulation gate. It is
/// distinct from the local-only `manual_pause` presentation flag.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct CoopPauseDecision {
    pub decision_id: u64,
    pub frame: u32,
    pub paused: bool,
}

/// Client → host: this seat adopted [`CoopPauseDecision`] at its exact frame.
/// The authenticated seat is stamped by the server; the nonce and frame stop a
/// late acknowledgement from releasing a different pause at the same boundary.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode,
)]
pub struct CoopPauseAck {
    pub decision_id: u64,
    pub frame: u32,
}

/// How long the host waits for every seat to acknowledge a pause decision's
/// boundary before evicting the missing seats and auto-resuming. Bounded so a
/// frozen or departed peer can never halt the whole session indefinitely
/// (the same rule as `MODAL_ACK_BUDGET_MS` and the snapshot-transition
/// deadline, [`crate::engine::transition_budget`]).
pub const COOP_PAUSE_BARRIER_MS: u64 = 60_000;

/// Story surfaces are opened by the host, including after client rollback.
/// Whether the session owns this modal's identity and acknowledgements, so the
/// host's decision is the only way to close it. Terminal mission-end pages are
/// shared for the same reason story pages are: a peer that never acknowledged
/// one must not be able to hold the others on the page.
pub fn is_session_shared_modal(kind: &ModalKind) -> bool {
    is_shared_story_modal(kind) || modal_session::is_terminal_summary(kind)
}

pub fn is_shared_story_modal(kind: &ModalKind) -> bool {
    matches!(
        kind,
        ModalKind::Dialog { .. }
            | ModalKind::PopupText { .. }
            | ModalKind::SherwoodReport
            | ModalKind::Debriefing { .. }
    )
}

/// Presentation-only progress for a shared modal occurrence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct ModalProgress {
    pub instance: ModalInstanceId,
    pub kind: ModalKind,
    pub accepted: [bool; crate::coop::MAX_PLAYERS],
    pub player_names: Vec<String>,
}

/// Presentation-only teammate cursor sample in world/map coordinates, never
/// screen pixels. Carries no simulation meaning: no command, snapshot or state
/// hash depends on it.
#[derive(Copy, Clone, Debug, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct CursorWireState {
    pub map_x: f32,
    pub map_y: f32,
    pub sprite_id: i32,
}

/// One on-the-wire message.  Encoded as a bitcode binary blob inside
/// each WebSocket frame.
#[derive(Clone, Debug, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub enum NetMsg {
    /// Client → server: opening handshake.
    Hello {
        protocol_version: u32,
        nickname: String,
        browser_auth: Option<BrowserPeerAuth>,
    },
    /// Server → client: handshake response.  Tells the client which
    /// seat it owns and gives it the mission seed it must use to
    /// initialise its sim deterministically.
    Welcome {
        your_seat: PlayerId,
        session_id: MultiplayerSessionId,
        mission_id: String,
        mission_seed: u64,
        sim_config: crate::engine::SimConfig,
        /// Host-selected presentation pack used only to derive stable logical
        /// speech durations. Each peer still plays its own active language.
        speech_timing_locale: Option<String>,
        host_nickname: String,
    },
    /// Server → client, after Hello and before Welcome: exact remote content
    /// required by this session. The server sends no snapshot or simulation
    /// traffic until the client validates/mounts it and returns ContentReady.
    ContentOffer { offer: DistributedModOffer },
    /// Client → server, see [`ContentRequest`].
    ContentRequest(ContentRequest),
    /// Client → server, see [`ContentReject`].
    ContentReject(ContentReject),
    /// Server → client, see [`ContentChunk`].
    ContentChunk(ContentChunk),
    /// Client → server: full content was hash-verified, admitted, and mounted.
    ContentReady { full_mod_sha256: [u8; 32] },
    /// Client → server: full content was hash-verified and cached by the
    /// interactive lobby, but this connection must not claim a gameplay seat.
    ContentPrepared { full_mod_sha256: [u8; 32] },
    /// Server → client: an understood opening request was rejected. A typed
    /// reason survives the relay path instead of becoming an opaque QUIC close.
    Reject { reason: String },
    /// Client → server: an input the client wants applied this tick,
    /// tagged with the sender's local frame at dispatch time.  The
    /// server uses `origin_frame` as a lower bound when assigning the
    /// shared target frame so a slightly-ahead client does not receive
    /// its own input in the past on localhost. It clamps the value to
    /// [`STATE_HASH_INTERVAL`] past the host cursor: a sender cannot
    /// schedule the host's future beyond the prediction lead.
    Input {
        origin_frame: u32,
        command: PlayerCommand,
    },
    /// Server → all peers: a tagged input ready for engine dispatch
    /// at `target_frame`.
    BroadcastInput {
        /// Server/host sim frame observed when this input was stamped.
        server_frame: u32,
        /// Sender's local sim frame at dispatch time, clamped to the host's
        /// accepted window (`server_frame + STATE_HASH_INTERVAL`).
        origin_frame: u32,
        target_frame: u32,
        input: PlayerInput,
    },
    /// Either direction, advisory.
    Note(String),
    /// Server → all peers, see [`StateHashReport`].
    StateHash(StateHashReport),
    /// Server → newly-handshaking peer: an authoritative engine
    /// snapshot for mid-mission joins. `engine_bytes` uses native bitcode.
    InitialSnapshot {
        frame: u32,
        engine_bytes: Vec<u8>,
        /// The sender's `robin_engine::replay::state_hash` of `engine_bytes`.
        state_hash: u64,
    },
    /// Client → server: this peer has loaded the mission, installed
    /// the host snapshot, and is ready to enter the synchronized sim.
    ReadyToSim { frame: u32 },
    /// Server → all peers: every expected player is loaded and ready;
    /// begin simulating `frame` at this wall-clock timestamp.
    BeginSim { frame: u32, start_epoch_ms: u64 },
    /// Client → server, see [`ModalProposal`].
    ModalProposal(ModalProposal),
    /// Server → clients, see [`ModalDecision`].
    ModalDecision(ModalDecision),
    /// Server → clients, see [`CoopPauseDecision`]. Host-only authorship.
    CoopPauseDecision(CoopPauseDecision),
    /// Client → server, see [`CoopPauseAck`]. Never authored by the host.
    CoopPauseAck(CoopPauseAck),
    /// Server → peer: abandon the current prediction future and perform a
    /// complete transport handshake. The next session starts from the host's
    /// latest authoritative full snapshot.
    ReconnectRequired { reason: String },
    /// Server → clients: validate and retain these exact serialized save bytes
    /// before acknowledging a host-authored mission transition.
    PrepareSnapshotTransition {
        id: SnapshotTransitionId,
        payload: SnapshotTransitionPayload,
    },
    /// Client → server: the exact transition bytes decoded and validated.
    SnapshotTransitionReady { id: SnapshotTransitionId },
    /// Server → clients: every connected peer retained the same bytes; all
    /// participants may now leave the mission and re-handshake.
    CommitSnapshotTransition { id: SnapshotTransitionId },
    Latency {
        from: PlayerId,
        to: PlayerId,
        nonce: u32,
        reply: bool,
    },
    /// Plain player text, never interpreted as a simulation command.
    ChatSend { text: String },
    /// Sender identity is supplied by the authenticated server.
    Chat { nickname: String, text: String },
    /// Host-authored acknowledgement progress; never dismisses a modal.
    ModalProgress(ModalProgress),
    /// Either direction: a presentation-only teammate cursor sample. The host
    /// overwrites `seat` with the authenticated sender before relaying.
    Cursor {
        seat: PlayerId,
        state: CursorWireState,
    },
}

/// Typed payload of [`NetEvent::Fatal`].
///
/// The engine does not know the transport's error types, so the event carries
/// the transport's own error behind a shared trait object. `Display` is the
/// transport error's message; callers that need the category downcast with
/// [`NetFatal::downcast_ref`]. `Arc` keeps `NetEvent: Clone` and lets the event
/// cross from the I/O thread to the game loop.
///
/// Not serde: `NetEvent` never goes on the wire.
#[derive(Clone, Debug)]
pub struct NetFatal(Arc<dyn std::error::Error + Send + Sync + 'static>);

impl NetFatal {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(error))
    }

    /// The transport error, when it has type `E`.
    pub fn downcast_ref<E: std::error::Error + 'static>(&self) -> Option<&E> {
        self.0.downcast_ref::<E>()
    }
}

impl std::fmt::Display for NetFatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for NetFatal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// One incoming wire event ready for the game loop.
#[derive(Clone, Debug)]
pub enum NetEvent {
    Latency {
        from: PlayerId,
        nonce: u32,
        reply: bool,
    },
    /// A peer's input arrived, ready to apply at `target_frame`.
    Input {
        server_frame: u32,
        origin_frame: u32,
        target_frame: u32,
        input: PlayerInput,
    },
    /// The server (or our own client connection) has decided we own
    /// this seat in the simulation.
    AssignedLocalSeat(PlayerId),
    /// Best-effort diagnostic from the network layer.
    Note(String),
    /// The connection ended.
    Disconnected,
    /// I/O thread successfully re-handshook with the server after a
    /// drop.  Followed by a fresh `AssignedLocalSeat`.
    Reconnected,
    /// Authoritative state hash and/or clock sample from the host at `frame`.
    PeerStateHash(StateHashReport),
    /// Mission construction state announced by the server in `Welcome`.
    /// Only the wasm path emits this; native captures it synchronously.
    MissionConfig {
        mission_id: String,
        rng_seed: u64,
        sim_config: crate::engine::SimConfig,
        speech_timing_locale: Option<String>,
    },
    /// A validated wire offer requiring local trust/cache admission before
    /// the transport is allowed to receive an engine snapshot.
    ContentOffer(DistributedModOffer),
    /// A bounded sequential content segment ready for durable staging.
    ContentChunk(ContentChunk),
    /// Unrecoverable transport/session compatibility failure.
    Fatal(NetFatal),
    /// Authoritative initial-state snapshot from the host.
    InitialSnapshot {
        frame: u32,
        engine_bytes: Vec<u8>,
        /// The sender's `robin_engine::replay::state_hash` of `engine_bytes`.
        state_hash: u64,
    },
    /// The server released the multiplayer start barrier.
    BeginSim {
        frame: u32,
        start_epoch_ms: u64,
    },
    /// A client asked the host to choose a modal result. Presentation may show
    /// this request, but only a host decision can close the modal.
    ModalProposal {
        from: PlayerId,
        proposal: ModalProposal,
    },
    /// The host chose the result for one exact modal occurrence.
    ModalDecision(ModalDecision),
    /// The host's authoritative cooperative-pause toggle, ready for the game
    /// loop to commit at `frame` into the canonical command stream.
    CoopPauseDecision(CoopPauseDecision),
    /// A seat confirmed it reached the decision boundary. Host game loop only.
    CoopPauseAck {
        seat: PlayerId,
        ack: CoopPauseAck,
    },
    ModalProgress(ModalProgress),
    PrepareSnapshotTransition {
        id: SnapshotTransitionId,
        payload: SnapshotTransitionPayload,
    },
    CommitSnapshotTransition {
        id: SnapshotTransitionId,
    },
    /// A teammate's presentation-only cursor sample, ready for the overlay.
    /// Never applied to the simulation.
    TeammateCursor {
        seat: PlayerId,
        state: CursorWireState,
    },
}

/// What the game loop pushes into the outgoing channel.
#[derive(Clone, Debug)]
pub enum NetOutbound {
    Latency {
        to: PlayerId,
        nonce: u32,
        reply: bool,
    },
    Chat {
        text: String,
    },
    Input {
        origin_frame: u32,
        command: PlayerCommand,
    },
    StateHash(StateHashReport),
    InitialSnapshot {
        frame: u32,
        engine_bytes: Vec<u8>,
        /// The sender's `robin_engine::replay::state_hash` of `engine_bytes`.
        state_hash: u64,
    },
    ReadyToSim {
        frame: u32,
    },
    ContentRequest(ContentRequest),
    ContentReject(ContentReject),
    ContentReady {
        full_mod_sha256: [u8; 32],
    },
    ContentPrepared {
        full_mod_sha256: [u8; 32],
    },
    ModalProposal(ModalProposal),
    ModalDecision(ModalDecision),
    /// Host-only: publish a cooperative-pause toggle to every seat.
    CoopPauseDecision(CoopPauseDecision),
    /// Client-only: confirm adoption of a host decision at its exact frame.
    CoopPauseAck(CoopPauseAck),
    ModalProgress(ModalProgress),
    /// The retained rollback horizon cannot incorporate an input from this
    /// seat. A client drops its whole live QUIC session and re-handshakes; the
    /// host drops the named peer so that peer follows the same reconnect path.
    /// The fresh handshake always carries the host's latest full snapshot.
    ReconnectForSnapshot {
        player_id: PlayerId,
        reason: String,
    },
    /// Host-only escalation: every connected client must discard its local
    /// future and rejoin from the same current authoritative snapshot.
    ReconnectAllForSnapshot {
        reason: String,
    },
    BeginSnapshotTransition {
        id: SnapshotTransitionId,
        payload: SnapshotTransitionPayload,
    },
    SnapshotTransitionReady {
        id: SnapshotTransitionId,
    },
    /// Local cursor sample to broadcast to teammates; never a simulation input.
    Cursor {
        seat: PlayerId,
        state: CursorWireState,
    },
}

/// Seats taking part in this session's simulation, one bit per [`PlayerId`].
///
/// Host-local policy, not game state: never serialized, never replayed and
/// never on the wire, so it needs no schema version. The host's server
/// publishes it (`crates/robin_rs/src/multiplayer/native/server.rs`) whenever
/// the simulation's seat set changes — on admission, on loss, when the start
/// barrier releases the mission and when the session drops every peer. A peer
/// never publishes: it does not decide a shared page, and the host's decisions
/// are the only authority it has.
///
/// This is the only set a shared page may await. `required_players` stays the
/// configured roster; a seat in the roster that is not in this mask cannot see
/// the page, so awaiting it would be waiting for a participant that is not in
/// the session's simulation.
#[derive(Clone, Debug)]
pub struct SessionSeats(Arc<AtomicU32>);

/// Bit for [`PlayerId::HOST`]. Every shared page's decision includes the host,
/// so a mask with no published seats still names it.
const HOST_SEAT_BIT: u32 = 1;

impl Default for SessionSeats {
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(HOST_SEAT_BIT)))
    }
}

impl SessionSeats {
    pub fn mask(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Publish the seats the transport has released into this session's
    /// simulation. Called by the host's server only.
    pub fn publish(&self, mask: u32) {
        assert_eq!(
            mask & HOST_SEAT_BIT,
            HOST_SEAT_BIT,
            "a session's simulation always contains its host"
        );
        assert_eq!(
            mask & !((1u32 << crate::coop::MAX_PLAYERS) - 1),
            0,
            "seat mask names a seat outside the roster"
        );
        self.0.store(mask, Ordering::Release);
    }
}

/// Whether `seat` is a member of `mask`.
pub fn seat_in_mask(mask: u32, seat: PlayerId) -> bool {
    mask & (1u32 << seat.0) != 0
}

/// Channel pair + frame cursor held by the [`crate::engine_manager::EngineManager`].
pub struct NetChannels {
    pub outgoing: NetOutboundSender,
    /// Events from the transport. Read through [`Self::try_recv_event`] or
    /// [`Self::recv_timeout_event`]: those release the channel's byte budget,
    /// which reading the raw receiver directly would leak.
    pub incoming: Receiver<NetEvent>,
    pub deferred_events: Arc<Mutex<std::collections::VecDeque<NetEvent>>>,
    pub frame_cursor: FrameCursor,
    /// Latest authoritative engine snapshot the host wants to share
    /// with newly-handshaking peers.  Set once after mission init via
    /// [`Self::set_initial_snapshot`]; the server's handshake handler
    /// reads it and sends `NetMsg::InitialSnapshot` to each new peer
    /// immediately after `Welcome`.
    pub initial_snapshot: InitialSnapshot,
    /// Seats in this session's simulation, published by the host transport.
    session_seats: SessionSeats,
    modal_sync: Arc<Mutex<ModalSyncState>>,
    /// Host-only bounded barrier for cooperative-pause acknowledgements.
    coop_pause_barrier: Arc<Mutex<CoopPauseBarrier>>,
    next_transition_sequence: AtomicU64,
    command_worker_closed: AtomicBool,
    gameplay_input_enabled: AtomicBool,
    /// Byte budget shared with the event sender; released as events leave the
    /// transport and deferred queues.
    event_bytes: Arc<EventByteBudget>,
    /// Commands produced while gameplay input was disabled in a window
    /// where they stay meaningful (a synchronized start), held in order
    /// until admission opens them again.
    deferred_inputs: Mutex<std::collections::VecDeque<PlayerCommand>>,
    defer_inputs: AtomicBool,
}

impl NetChannels {
    /// Build the channels + cursor.  Returns `(NetChannels,
    /// incoming_tx, outgoing_rx, frame_cursor, snapshot_arc)`; the
    /// transport thread keeps the latter four.
    pub fn new() -> (
        Self,
        NetEventSender,
        Receiver<NetOutbound>,
        FrameCursor,
        InitialSnapshot,
    ) {
        Self::with_limits(
            MAX_INCOMING_EVENTS,
            MAX_OUTGOING_COMMANDS,
            MAX_QUEUED_EVENT_BYTES,
        )
    }

    /// [`Self::new`] with explicit capacities: the test seam for the byte budget.
    fn with_limits(
        incoming_events: usize,
        outgoing_commands: usize,
        queued_event_bytes: usize,
    ) -> (
        Self,
        NetEventSender,
        Receiver<NetOutbound>,
        FrameCursor,
        InitialSnapshot,
    ) {
        let (out_tx, out_rx) = sync_channel::<NetOutbound>(outgoing_commands);
        let (in_tx, in_rx) = sync_channel::<NetEvent>(incoming_events);
        let event_bytes = EventByteBudget::new(queued_event_bytes);
        let in_tx = NetEventSender::with_budget(in_tx, Arc::clone(&event_bytes));
        let cursor = new_frame_cursor();
        let snapshot = Arc::new(std::sync::Mutex::new(None));
        let deferred_events = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let session_seats = SessionSeats::default();
        (
            Self {
                outgoing: out_tx,
                incoming: in_rx,
                deferred_events,
                frame_cursor: Arc::clone(&cursor),
                initial_snapshot: Arc::clone(&snapshot),
                session_seats: session_seats.clone(),
                modal_sync: Arc::new(Mutex::new(ModalSyncState::new(session_seats))),
                coop_pause_barrier: Arc::new(Mutex::new(CoopPauseBarrier::new())),
                next_transition_sequence: AtomicU64::new(0),
                command_worker_closed: AtomicBool::new(false),
                gameplay_input_enabled: AtomicBool::new(true),
                event_bytes,
                deferred_inputs: Mutex::new(std::collections::VecDeque::new()),
                defer_inputs: AtomicBool::new(false),
            },
            in_tx,
            out_rx,
            cursor,
            snapshot,
        )
    }

    /// The seats this session's simulation contains, shared with the host's
    /// transport so a page never awaits a seat that cannot see it.
    pub fn session_seats(&self) -> &SessionSeats {
        &self.session_seats
    }

    /// Host-only: begin the bounded pause-acknowledgement barrier for a
    /// decision, awaiting every seat currently in the simulation.
    pub fn begin_coop_pause_barrier(&self, decision: CoopPauseDecision, now_ms: u64) {
        self.coop_pause_barrier
            .lock()
            .expect("coop-pause barrier lock poisoned")
            .begin(decision, self.session_seats.mask(), now_ms);
    }

    /// Host-only: a seat acknowledged reaching the decision boundary.
    pub fn acknowledge_coop_pause(&self, seat: PlayerId, ack: CoopPauseAck) {
        self.coop_pause_barrier
            .lock()
            .expect("coop-pause barrier lock poisoned")
            .acknowledge(seat, ack.decision_id, ack.frame);
    }

    /// Host-only: advance the barrier deadline. Returns a resume decision when
    /// the deadline passed and seats were evicted.
    pub fn tick_coop_pause_barrier(
        &self,
        now_ms: u64,
        next_frame: u32,
    ) -> coop_pause::PauseBarrierOutcome {
        self.coop_pause_barrier
            .lock()
            .expect("coop-pause barrier lock poisoned")
            .tick(now_ms, next_frame)
    }

    /// Forget any pending pause barrier (session teardown / snapshot restore).
    pub fn clear_coop_pause_barrier(&self) {
        self.coop_pause_barrier
            .lock()
            .expect("coop-pause barrier lock poisoned")
            .clear();
    }

    /// Cache an initial-state snapshot the host will offer to every
    /// new peer that handshakes.
    pub fn set_initial_snapshot(&self, frame: u32, engine: &Engine) {
        // Bytes and hash from one engine state: a peer verifies exactly the
        // state it decodes against this declared hash.
        let snapshot = InitialSnapshotData {
            frame,
            state_hash: crate::replay::state_hash(engine),
            engine_bytes: engine.encode_native_snapshot(),
        };
        *self
            .initial_snapshot
            .lock()
            .expect("multiplayer initial snapshot lock poisoned") = Some(snapshot);
    }

    /// Required commands must reach the worker. A closed or full worker is not
    /// an idle connection and callers must propagate or explicitly report this
    /// failure.
    fn send_required(&self, command: NetOutbound) -> Result<(), String> {
        match self.outgoing.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                Err("multiplayer transport command queue is full".to_string())
            }
            Err(TrySendError::Disconnected(_)) => {
                self.command_worker_closed.store(true, Ordering::Release);
                Err("multiplayer transport worker is closed".to_string())
            }
        }
    }

    /// Cache an authoritative host snapshot and push it to peers
    /// that already handshook before the cache was populated.
    pub fn publish_initial_snapshot(&self, frame: u32, engine: &Engine) -> Result<(), String> {
        self.set_initial_snapshot(frame, engine);
        let snapshot = self
            .initial_snapshot
            .lock()
            .expect("multiplayer initial snapshot lock poisoned")
            .clone()
            .expect("initial snapshot was just published");
        let InitialSnapshotData {
            frame,
            state_hash,
            engine_bytes,
        } = snapshot;
        self.send_required(NetOutbound::InitialSnapshot {
            frame,
            engine_bytes,
            state_hash,
        })
    }

    /// Publish a restored startup boundary before input scheduling is enabled.
    pub fn publish_startup_snapshot(&self, frame: u32, engine: &Engine) -> Result<(), String> {
        self.publish_frame(frame);
        self.publish_initial_snapshot(frame, engine)?;
        self.send_ready_to_sim(frame)
    }

    /// Announce that this process has loaded the mission, adopted any
    /// required initial snapshot, and is ready for the host-controlled
    /// sim start barrier.
    pub fn send_ready_to_sim(&self, frame: u32) -> Result<(), String> {
        self.send_required(NetOutbound::ReadyToSim { frame })
    }

    pub fn request_content(
        &self,
        full_mod_sha256: [u8; 32],
        resume_offset: u64,
    ) -> Result<(), String> {
        self.send_required(NetOutbound::ContentRequest(ContentRequest {
            full_mod_sha256,
            resume_offset,
        }))
    }

    pub fn reject_content(&self, full_mod_sha256: [u8; 32], reason: String) {
        // Rejection already terminates the local admission. Reporting it to a
        // peer is best effort; retain the original local failure if it is gone.
        if let Err(error) = self.send_required(NetOutbound::ContentReject(ContentReject {
            full_mod_sha256,
            reason: bounded_safe_diagnostic(&reason, MAX_REJECT_REASON_BYTES),
        })) {
            tracing::warn!(%error, "could not notify peer of content rejection");
        }
    }

    pub fn send_content_ready(&self, full_mod_sha256: [u8; 32]) -> Result<(), String> {
        self.send_required(NetOutbound::ContentReady { full_mod_sha256 })
    }

    pub fn send_content_prepared(&self, full_mod_sha256: [u8; 32]) -> Result<(), String> {
        self.send_required(NetOutbound::ContentPrepared { full_mod_sha256 })
    }

    /// Poll a network event, including events deferred by nested UI
    /// loops that only consumed modal-specific messages.
    pub fn try_recv_event(&self) -> Result<NetEvent, std::sync::mpsc::TryRecvError> {
        if self.command_worker_closed.load(Ordering::Acquire) {
            return Err(std::sync::mpsc::TryRecvError::Disconnected);
        }
        if let Some(event) = self
            .deferred_events
            .lock()
            .expect("multiplayer deferred event queue poisoned")
            .pop_front()
        {
            self.event_bytes.release(net_event_bytes(&event));
            return Ok(event);
        }
        let event = self.incoming.try_recv()?;
        self.event_bytes.release(net_event_bytes(&event));
        Ok(event)
    }

    /// Blocking receive for owners that wait on the game loop's behalf. Use
    /// this instead of the raw receiver so the byte budget stays exact.
    pub fn recv_timeout_event(
        &self,
        timeout: std::time::Duration,
    ) -> Result<NetEvent, std::sync::mpsc::RecvTimeoutError> {
        let event = self.incoming.recv_timeout(timeout)?;
        self.event_bytes.release(net_event_bytes(&event));
        Ok(event)
    }

    /// Poll only the transport receiver.  Modal loops use this to
    /// avoid repeatedly re-reading their own deferred events.
    pub fn try_recv_transport_event(&self) -> Result<NetEvent, std::sync::mpsc::TryRecvError> {
        if self.command_worker_closed.load(Ordering::Acquire) {
            return Err(std::sync::mpsc::TryRecvError::Disconnected);
        }
        let event = self.incoming.try_recv()?;
        self.event_bytes.release(net_event_bytes(&event));
        Ok(event)
    }

    /// Queue events ahead of unread transport events for the main
    /// game-loop drain, behind those already deferred. Deferred batches
    /// keep arrival order across calls: simulation inputs must apply in
    /// the order every peer received them, so a later single-event
    /// deferral must never jump ahead of an earlier one. Refused whole
    /// when the queue cannot hold the batch: a caller must never lose a
    /// transport event to a silent drop.
    pub fn try_defer_events(&self, events: Vec<NetEvent>) -> Result<(), DeferredQueueFull> {
        if events.is_empty() {
            return Ok(());
        }
        let bytes = events.iter().map(net_event_bytes).sum::<usize>();
        let mut deferred = self
            .deferred_events
            .lock()
            .expect("multiplayer deferred event queue poisoned");
        if events.len() > MAX_DEFERRED_EVENTS.saturating_sub(deferred.len())
            || !self.event_bytes.try_reserve(bytes)
        {
            return Err(DeferredQueueFull {
                queued: deferred.len(),
                requested: events.len(),
            });
        }
        deferred.extend(events);
        Ok(())
    }

    /// Update the frame cursor.  Call once per tick from the game
    /// loop with the engine's `sim_frame`.
    pub fn publish_frame(&self, frame: u32) {
        self.frame_cursor.store(frame, Ordering::Relaxed);
    }

    pub fn current_frame(&self) -> u32 {
        self.frame_cursor.load(Ordering::Relaxed)
    }

    /// Install the host-generated session identity learned during Welcome.
    /// Reinstalling the same identity on reconnect is idempotent; changing it
    /// in-place is a fatal session mismatch.
    pub fn install_session_id(&self, session_id: MultiplayerSessionId) -> Result<(), String> {
        let mut sync = self
            .modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?;
        match sync.session_id {
            Some(current) if current != session_id => Err(format!(
                "multiplayer session identity changed from {current:?} to {session_id:?}"
            )),
            Some(_) => Ok(()),
            None => {
                sync.session_id = Some(session_id);
                Ok(())
            }
        }
    }

    pub fn session_id(&self) -> Result<MultiplayerSessionId, String> {
        self.modal_sync
            .lock()
            .map_err(|_| "multiplayer modal state lock is poisoned".to_string())?
            .session_id
            .ok_or_else(|| "multiplayer session identity is not installed".to_string())
    }

    /// Admission controls gameplay input independently of chat and readiness.
    ///
    /// Re-enabling flushes commands held by [`Self::set_defer_inputs`], in
    /// the order they were produced.
    pub fn set_gameplay_input_enabled(&self, enabled: bool) {
        self.gameplay_input_enabled
            .store(enabled, Ordering::Relaxed);
        if !enabled {
            // A held start window that is abandoned before it opens (a
            // reconnect replaces the session) must not replay its commands
            // into whatever runs next. When deferral is still on the window is
            // merely not open yet, so the queue is kept.
            if !self.defer_inputs.load(Ordering::Relaxed) {
                self.deferred_inputs
                    .lock()
                    .expect("multiplayer deferred input queue poisoned")
                    .clear();
            }
            return;
        }
        let deferred = {
            let mut queue = self
                .deferred_inputs
                .lock()
                .expect("multiplayer deferred input queue poisoned");
            std::mem::take(&mut *queue)
        };
        let origin_frame = self.frame_cursor.load(Ordering::Relaxed);
        for command in deferred {
            if let Err(error) = self.send_required(NetOutbound::Input {
                origin_frame,
                command,
            }) {
                tracing::warn!(%error, "deferred multiplayer input could not be sent");
                break;
            }
        }
    }

    /// Hold commands produced while gameplay input is disabled instead of
    /// dropping them. Only a synchronized start sets this: the window whose
    /// commands are still meaningful once admission opens. Recovery from a
    /// diverged timeline must leave it off, so stale commands are never
    /// replayed into a replacement session.
    pub fn set_defer_inputs(&self, defer: bool) {
        self.defer_inputs.store(defer, Ordering::Relaxed);
    }

    /// Push a locally-produced [`PlayerCommand`] onto the wire.
    pub fn send_input(&self, cmd: PlayerCommand) -> Result<(), String> {
        if !self.gameplay_input_enabled.load(Ordering::Relaxed) {
            if self.defer_inputs.load(Ordering::Relaxed) {
                self.deferred_inputs
                    .lock()
                    .expect("multiplayer deferred input queue poisoned")
                    .push_back(cmd);
            } else {
                tracing::debug!(
                    "ignoring local gameplay input while multiplayer admission is pending"
                );
            }
            return Ok(());
        }
        let origin_frame = self.frame_cursor.load(Ordering::Relaxed);
        self.send_required(NetOutbound::Input {
            origin_frame,
            command: cmd,
        })
    }

    /// Push an authoritative state hash for `frame`.  Server-side only.
    pub fn send_state_hash(
        &self,
        frame: u32,
        hash: u64,
        clock_frame: u32,
        ms_until_next_frame: u32,
    ) -> Result<(), String> {
        self.send_required(NetOutbound::StateHash(StateHashReport {
            frame,
            hash: Some(hash),
            clock_frame: Some(clock_frame),
            ms_until_next_frame: Some(ms_until_next_frame),
        }))
    }

    /// Publish the host frame schedule without a state hash.
    ///
    /// The schedule is the clock every peer paces against, and it is carried
    /// on the same message as the periodic hash. A host whose hash path is
    /// held (a reconnect or a prepared snapshot transition) still owes its
    /// peers the clock, so the two publications are separate decisions.
    pub fn send_clock(&self, clock_frame: u32, ms_until_next_frame: u32) -> Result<(), String> {
        self.send_required(NetOutbound::StateHash(StateHashReport {
            frame: clock_frame,
            hash: None,
            clock_frame: Some(clock_frame),
            ms_until_next_frame: Some(ms_until_next_frame),
        }))
    }

    pub fn reconnect_for_snapshot(
        &self,
        player_id: PlayerId,
        reason: String,
    ) -> Result<(), String> {
        self.outgoing
            .try_send(NetOutbound::ReconnectForSnapshot { player_id, reason })
            .map_err(|_| "multiplayer snapshot reconnect channel is closed".to_string())
    }

    pub fn reconnect_all_for_snapshot(&self, reason: String) -> Result<(), String> {
        self.outgoing
            .try_send(NetOutbound::ReconnectAllForSnapshot { reason })
            .map_err(|_| "multiplayer snapshot reconnect channel is closed".to_string())
    }

    /// Begin a host-authoritative save/load transition. The payload is encoded
    /// by the caller exactly once and cloned unchanged to every peer.
    /// `state_hash` is the sender's hash of the engine inside `save_bytes`.
    pub fn begin_snapshot_transition(
        &self,
        mission_id: u32,
        save_bytes: Vec<u8>,
        state_hash: u64,
    ) -> Result<SnapshotTransitionId, String> {
        let session_id = self.session_id()?;
        let sequence = self
            .next_transition_sequence
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(|| "multiplayer snapshot transition counter overflowed".to_string())?;
        let id = SnapshotTransitionId {
            session_id,
            sequence,
        };
        self.outgoing
            .try_send(NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id,
                    save_bytes,
                    state_hash,
                },
            })
            .map_err(|_| "multiplayer snapshot transition channel is closed".to_string())?;
        Ok(id)
    }

    /// `state_hash` is the sender's hash of the engine inside `engine_bytes`.
    pub fn begin_campaign_exit_transition(
        &self,
        exit_code: crate::game_operation::GameCode,
        engine_bytes: Vec<u8>,
        state_hash: u64,
    ) -> Result<SnapshotTransitionId, String> {
        let session_id = self.session_id()?;
        let sequence = self
            .next_transition_sequence
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(|| "multiplayer snapshot transition counter overflowed".to_string())?;
        let id = SnapshotTransitionId {
            session_id,
            sequence,
        };
        self.outgoing
            .try_send(NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::CampaignExit {
                    exit_code,
                    engine_bytes,
                    state_hash,
                },
            })
            .map_err(|_| "multiplayer campaign transition channel is closed".to_string())?;
        Ok(id)
    }

    pub fn acknowledge_snapshot_transition(&self, id: SnapshotTransitionId) -> Result<(), String> {
        self.outgoing
            .try_send(NetOutbound::SnapshotTransitionReady { id })
            .map_err(|_| "multiplayer snapshot transition channel is closed".to_string())
    }
}

/// Encode a [`NetMsg`] as a binary iroh-stream payload.
pub fn encode_msg(msg: &NetMsg) -> Vec<u8> {
    bitcode::encode(msg)
}

/// Decode and structurally validate a binary iroh-stream payload.
pub fn decode_msg(bytes: &[u8]) -> Result<NetMsg, String> {
    let message: NetMsg = bitcode::decode(bytes).map_err(|error| error.to_string())?;
    match &message {
        NetMsg::Hello {
            nickname,
            browser_auth,
            ..
        } => {
            validate_display_name(nickname)
                .map_err(|error| format!("invalid peer display name: {error}"))?;
            if let Some(auth) = browser_auth
                && (auth.join_code.len() > MAX_JOIN_CODE_BYTES
                    || auth.durable_public_key == [0; 32]
                    || auth.signature.len() != 64)
            {
                return Err("invalid bounded browser seat authentication".to_string());
            }
        }
        NetMsg::Welcome {
            your_seat,
            mission_id,
            host_nickname,
            session_id,
            sim_config,
            ..
        } => {
            if your_seat.0 == 0 || session_id.0 == [0; 32] {
                return Err("host sent invalid seat/session identity".to_string());
            }
            validate_mission_id(mission_id)
                .map_err(|error| format!("host sent invalid mission id: {error}"))?;
            validate_display_name(host_nickname)
                .map_err(|error| format!("invalid host display name: {error}"))?;
            sim_config.coop.validate()?;
            sim_config
                .validate()
                .map_err(|error| format!("host sent invalid simulation configuration: {error}"))?;
        }
        NetMsg::ContentReject(ContentReject { reason, .. }) | NetMsg::Reject { reason } => {
            validate_safe_display_text(
                "multiplayer rejection reason",
                reason,
                MAX_REJECT_REASON_BYTES,
            )?;
        }
        NetMsg::ChatSend { text } | NetMsg::Chat { text, .. } => {
            validate_safe_display_text("chat message", text, 512)?;
            if text.trim().is_empty() {
                return Err("empty chat message".into());
            }
            if let NetMsg::Chat { nickname, .. } = &message {
                validate_display_name(nickname).map_err(|e| e.to_string())?;
            }
        }
        NetMsg::Note(note) => {
            validate_safe_display_text("multiplayer note", note, MAX_NOTE_BYTES)?;
        }
        NetMsg::InitialSnapshot { engine_bytes, .. }
            if engine_bytes.len() > MAX_SNAPSHOT_FRAME_BYTES =>
        {
            return Err("multiplayer snapshot exceeds its decoded size limit".to_string());
        }
        NetMsg::ReconnectRequired { reason }
            if reason.is_empty() || reason.len() > MAX_REJECT_REASON_BYTES =>
        {
            return Err("invalid multiplayer reconnect reason".to_string());
        }
        NetMsg::PrepareSnapshotTransition { payload, .. } => {
            let bytes = match payload {
                SnapshotTransitionPayload::Save { save_bytes, .. } => save_bytes,
                SnapshotTransitionPayload::CampaignExit { engine_bytes, .. } => engine_bytes,
            };
            if bytes.len() > MAX_SNAPSHOT_FRAME_BYTES {
                return Err(
                    "multiplayer transition snapshot exceeds its decoded size limit".into(),
                );
            }
        }
        NetMsg::Cursor { state, .. } if !state.map_x.is_finite() || !state.map_y.is_finite() => {
            return Err("cursor coordinates must be finite".to_string());
        }
        _ => {}
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    /// The shared payload structs replaced inline struct variants. These bytes
    /// and JSON strings were captured from the former `NetMsg` definition
    /// (inline `{ .. }` variants) and must never change: bitcode enum
    /// discriminants follow variant order and a newtype around a struct encodes
    /// exactly like the inline fields.
    #[test]
    fn shared_payload_variants_keep_golden_wire_bytes() {
        use super::*;
        let instance = ModalInstanceId {
            session_id: MultiplayerSessionId([7; 32]),
            opened_frame: 123,
            occurrence: 9,
        };
        let cases: [(NetMsg, &[u8]); 5] = [
            (
                NetMsg::ContentRequest(ContentRequest {
                    full_mod_sha256: [0xab; 32],
                    resume_offset: 0x0102_0304_0506,
                }),
                &[
                    0x03, 0x09, 0xab, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x05, 0x04, 0x03, 0x02,
                    0x01, 0x00, 0x00,
                ],
            ),
            (
                NetMsg::ContentChunk(ContentChunk {
                    full_mod_sha256: [1; 32],
                    offset: 4096,
                    total_bytes: 9000,
                    bytes: vec![9, 8, 7, 6],
                }),
                &[
                    0x05, 0x0a, 0xff, 0xff, 0xff, 0xff, 0x04, 0x00, 0x10, 0x04, 0x28, 0x23, 0x04,
                    0x02, 0x89, 0x67,
                ],
            ),
            (
                NetMsg::StateHash(StateHashReport {
                    frame: 250,
                    hash: Some(0xdead_beef_cafe),
                    clock_frame: None,
                    ms_until_next_frame: Some(17),
                }),
                &[
                    0x0c, 0x04, 0xfa, 0x01, 0x00, 0xfe, 0xca, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                    0x00, 0x01, 0x04, 0x11,
                ],
            ),
            (
                NetMsg::ModalProposal(ModalProposal {
                    instance,
                    kind: ModalKind::Dialog { dialog_id: 42 },
                    result: DialogResult::Load { slot: 3 },
                    requested_frame: 77,
                }),
                &[
                    0x10, 0x09, 0x07, 0x00, 0x00, 0x00, 0x00, 0x04, 0x7b, 0x06, 0x09, 0x00, 0x04,
                    0x2a, 0x03, 0x04, 0x03, 0x04, 0x4d,
                ],
            ),
            (
                NetMsg::ModalDecision(ModalDecision {
                    instance,
                    kind: ModalKind::SherwoodReport,
                    result: DialogResult::Aborted,
                    decision_frame: 5,
                }),
                &[
                    0x11, 0x09, 0x07, 0x00, 0x00, 0x00, 0x00, 0x04, 0x7b, 0x06, 0x09, 0x02, 0x01,
                    0x04, 0x05,
                ],
            ),
        ];
        for (message, golden) in &cases {
            assert_eq!(encode_msg(message), *golden, "{message:?}");
        }
        assert_eq!(
            serde_json::to_string(&cases[2].0).unwrap(),
            r#"{"StateHash":{"frame":250,"hash":244837814094590,"clock_frame":null,"ms_until_next_frame":17}}"#
        );
        let session_json = format!("[{}]", ["7"; 32].join(","));
        assert_eq!(
            serde_json::to_string(&cases[3].0).unwrap(),
            format!(
                r#"{{"ModalProposal":{{"instance":{{"session_id":{session_json},"opened_frame":123,"occurrence":9}},"kind":{{"Dialog":{{"dialog_id":42}}}},"result":{{"Load":{{"slot":3}}}},"requested_frame":77}}}}"#
            )
        );
        let hash_json = format!("[{}]", ["171"; 32].join(","));
        assert_eq!(
            serde_json::to_string(&cases[0].0).unwrap(),
            format!(
                r#"{{"ContentRequest":{{"full_mod_sha256":{hash_json},"resume_offset":1108152157446}}}}"#
            )
        );
    }

    #[test]
    fn cursor_wire_state_roundtrips_through_bitcode() {
        let msg = NetMsg::Cursor {
            seat: PlayerId(3),
            state: CursorWireState {
                map_x: 512.25,
                map_y: -7.5,
                sprite_id: 168,
            },
        };
        let decoded = decode_msg(&encode_msg(&msg)).unwrap();
        assert!(
            matches!(
                &decoded,
                NetMsg::Cursor {
                    seat: PlayerId(3),
                    ..
                }
            ),
            "unexpected decoded message: {decoded:?}"
        );
        let NetMsg::Cursor { seat, state } = &decoded else {
            panic!("expected a cursor message: {decoded:?}");
        };
        assert_eq!(seat.0, 3);
        assert_eq!(state.map_x, 512.25);
        assert_eq!(state.map_y, -7.5);
        assert_eq!(state.sprite_id, 168);
    }

    #[test]
    fn native_snapshot_round_trip_preserves_the_state_hash() {
        use super::*;
        let (engine, _assets) = crate::test_support::fresh_engine();
        let bytes = engine.encode_native_snapshot();
        let decoded = Engine::decode_native_snapshot(&bytes).expect("native snapshot round-trips");
        assert_eq!(
            crate::replay::state_hash(&decoded),
            crate::replay::state_hash(&engine)
        );
    }

    #[test]
    fn non_finite_cursor_coordinates_are_rejected() {
        let msg = NetMsg::Cursor {
            seat: PlayerId(1),
            state: CursorWireState {
                map_x: f32::NAN,
                map_y: 0.0,
                sprite_id: 1,
            },
        };
        assert!(decode_msg(&encode_msg(&msg)).is_err());
    }

    #[test]
    fn required_sends_fail_and_close_polling_even_with_live_event_sender() {
        use super::*;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        drop(outgoing);
        assert!(channels.send_ready_to_sim(0).is_err());
        assert!(channels.request_content([1; 32], 0).is_err());
        assert!(channels.send_content_ready([1; 32]).is_err());
        assert!(channels.send_content_prepared([1; 32]).is_err());
        assert!(
            channels
                .send_input(PlayerCommand::QuitMissionRequested)
                .is_err()
        );
        assert!(channels.send_state_hash(0, 0, 0, 0).is_err());
        assert!(matches!(
            channels.try_recv_event(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            channels.try_recv_transport_event(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn deferred_events_keep_fifo_order_before_transport_closure() {
        use super::*;
        let (channels, incoming, _outgoing, _, _) = NetChannels::new();
        incoming.send(NetEvent::Note("transport".into())).unwrap();
        channels
            .try_defer_events(vec![NetEvent::Note("older".into())])
            .unwrap();
        channels
            .try_defer_events(vec![
                NetEvent::Note("first".into()),
                NetEvent::Note("second".into()),
            ])
            .unwrap();
        drop(incoming);
        for expected in ["older", "first", "second", "transport"] {
            assert!(
                matches!(channels.try_recv_event(), Ok(NetEvent::Note(message)) if message == expected)
            );
        }
        assert!(matches!(
            channels.try_recv_event(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    /// H40 tick-25 desync (S1): at mission entry the host's modal loop
    /// defers each incoming simulation input as its own single-event
    /// batch. Those deferrals must keep arrival order — an
    /// unselect-all followed by appends must drain in that order, or
    /// the host applies the burst reversed (selects, then unselect)
    /// while the peer applies it in order and the seats diverge.
    #[test]
    fn deferred_input_events_keep_arrival_order_across_single_defers() {
        use super::*;
        use crate::element::EntityId;
        use crate::entity_id::PcId;
        let (channels, _incoming, _outgoing, _, _) = NetChannels::new();
        let commands = [
            PlayerCommand::UnselectAllPcs,
            PlayerCommand::SelectPc {
                pc_id: EntityId::Pc(PcId(51)),
                append: true,
            },
            PlayerCommand::SelectPc {
                pc_id: EntityId::Pc(PcId(52)),
                append: true,
            },
            PlayerCommand::SelectPc {
                pc_id: EntityId::Pc(PcId(53)),
                append: true,
            },
            PlayerCommand::SelectPc {
                pc_id: EntityId::Pc(PcId(54)),
                append: true,
            },
        ];
        for command in &commands {
            channels
                .try_defer_events(vec![NetEvent::Input {
                    server_frame: 0,
                    origin_frame: 0,
                    target_frame: 2,
                    input: PlayerInput::new(PlayerId::HOST, command.clone()),
                }])
                .unwrap();
        }
        let mut drained = Vec::new();
        for _ in 0..commands.len() {
            match channels.try_recv_event() {
                Ok(NetEvent::Input { input, .. }) => drained.push(input.command),
                other => panic!("expected deferred input, got {other:?}"),
            }
        }
        assert_eq!(drained.len(), commands.len());
        for (expected, actual) in commands.iter().zip(&drained) {
            assert_eq!(format!("{expected:?}"), format!("{actual:?}"));
        }
    }

    #[test]
    fn incoming_event_queue_is_bounded_and_reports_full() {
        use super::*;
        let (channels, incoming, _outgoing, _, _) = NetChannels::new();
        for index in 0..MAX_INCOMING_EVENTS {
            incoming
                .try_send(NetEvent::Note(index.to_string()))
                .unwrap();
        }
        assert!(matches!(
            incoming.try_send(NetEvent::Note("overflow".into())),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        // A drained slot admits the next event and FIFO order is preserved.
        assert!(matches!(channels.try_recv_event(), Ok(NetEvent::Note(note)) if note == "0"));
        incoming
            .try_send(NetEvent::Note("after drain".into()))
            .unwrap();
        for index in 1..MAX_INCOMING_EVENTS {
            assert!(
                matches!(channels.try_recv_event(), Ok(NetEvent::Note(note)) if note == index.to_string())
            );
        }
        assert!(
            matches!(channels.try_recv_event(), Ok(NetEvent::Note(note)) if note == "after drain")
        );
    }

    #[test]
    fn event_byte_budget_bounds_large_payloads_and_is_released_on_receive() {
        use super::*;
        let (channels, incoming, _outgoing, _, _) = NetChannels::with_limits(8, 8, 8);
        incoming
            .try_send(NetEvent::InitialSnapshot {
                frame: 0,
                engine_bytes: vec![0; 8],
                state_hash: 0,
            })
            .unwrap();
        assert!(matches!(
            incoming.try_send(NetEvent::InitialSnapshot {
                frame: 0,
                engine_bytes: vec![0; 1],
                state_hash: 0,
            }),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        // Receiving releases the payload's budget.
        assert!(matches!(
            channels.try_recv_event(),
            Ok(NetEvent::InitialSnapshot { .. })
        ));
        incoming
            .try_send(NetEvent::InitialSnapshot {
                frame: 0,
                engine_bytes: vec![0; 8],
                state_hash: 0,
            })
            .unwrap();
    }

    #[test]
    fn outgoing_command_queue_is_bounded_and_reports_full() {
        use super::*;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        for index in 0..MAX_OUTGOING_COMMANDS {
            channels
                .outgoing
                .try_send(NetOutbound::ReconnectAllForSnapshot {
                    reason: index.to_string(),
                })
                .unwrap();
        }
        assert!(matches!(
            channels
                .outgoing
                .try_send(NetOutbound::ReconnectAllForSnapshot {
                    reason: "overflow".into()
                }),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        assert!(matches!(
            outgoing.try_recv(),
            Ok(NetOutbound::ReconnectAllForSnapshot { reason }) if reason == "0"
        ));
        channels
            .outgoing
            .try_send(NetOutbound::ReconnectAllForSnapshot {
                reason: "after drain".into(),
            })
            .unwrap();
        for index in 1..MAX_OUTGOING_COMMANDS {
            assert!(matches!(
                outgoing.try_recv(),
                Ok(NetOutbound::ReconnectAllForSnapshot { reason }) if reason == index.to_string()
            ));
        }
        assert!(matches!(
            outgoing.try_recv(),
            Ok(NetOutbound::ReconnectAllForSnapshot { reason }) if reason == "after drain"
        ));
    }

    #[test]
    fn deferred_event_overflow_is_an_error_not_a_drop() {
        use super::*;
        let (channels, _incoming, _outgoing, _, _) = NetChannels::new();
        for index in 0..MAX_DEFERRED_EVENTS {
            channels
                .try_defer_events(vec![NetEvent::Note(index.to_string())])
                .unwrap();
        }
        assert_eq!(
            channels.try_defer_events(vec![NetEvent::Note("overflow".into())]),
            Err(DeferredQueueFull {
                queued: MAX_DEFERRED_EVENTS,
                requested: 1,
            })
        );
        // Nothing already deferred was lost. Single-event batches drain
        // in deferral order.
        for index in 0..MAX_DEFERRED_EVENTS {
            assert!(
                matches!(channels.try_recv_event(), Ok(NetEvent::Note(note)) if note == index.to_string())
            );
        }
        assert!(matches!(
            channels.try_recv_event(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn inputs_posted_before_the_start_gate_are_sent_once_admission_opens() {
        use super::*;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        channels.set_defer_inputs(true);
        channels.set_gameplay_input_enabled(false);
        channels
            .send_input(PlayerCommand::QuitMissionRequested)
            .unwrap();
        assert!(
            outgoing.try_recv().is_err(),
            "a command posted while the synchronized start is pending is held, not sent"
        );
        channels.set_defer_inputs(false);
        channels.set_gameplay_input_enabled(true);
        match outgoing
            .try_recv()
            .expect("the held command is sent when admission opens")
        {
            NetOutbound::Input {
                origin_frame,
                command,
            } => {
                assert_eq!(origin_frame, 0);
                assert!(matches!(command, PlayerCommand::QuitMissionRequested));
            }
            _ => panic!("wrong outbound"),
        }
    }

    #[test]
    fn commands_held_for_a_start_are_discarded_when_a_reconnect_replaces_it() {
        use super::*;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        channels.set_defer_inputs(true);
        channels.set_gameplay_input_enabled(false);
        channels
            .send_input(PlayerCommand::QuitMissionRequested)
            .unwrap();
        // The reconnect begins: deferral ends and input stays disabled, so the
        // held command belongs to a session that is being replaced.
        channels.set_defer_inputs(false);
        channels.set_gameplay_input_enabled(false);
        // The replacement session opens its gate.
        channels.set_gameplay_input_enabled(true);
        assert!(
            outgoing.try_recv().is_err(),
            "a command held for the replaced start must not replay into the replacement"
        );
    }

    #[test]
    fn inputs_posted_during_recovery_are_not_replayed_after_it() {
        use super::*;
        let (channels, _incoming, outgoing, _, _) = NetChannels::new();
        channels.set_defer_inputs(false);
        channels.set_gameplay_input_enabled(false);
        channels
            .send_input(PlayerCommand::QuitMissionRequested)
            .unwrap();
        channels.set_gameplay_input_enabled(true);
        assert!(
            outgoing.try_recv().is_err(),
            "a command from a diverged timeline is never replayed into the replacement"
        );
    }

    #[test]
    #[ignore = "requires LLVM unwind support; run with profile.test.package.robin_engine.codegen-backend=llvm"]
    fn poisoned_deferred_queue_is_not_silently_skipped() {
        use super::*;
        let (channels, incoming, _outgoing, _, _) = NetChannels::new();
        let queue = Arc::clone(&channels.deferred_events);
        assert!(
            std::thread::spawn(move || {
                let _guard = queue.lock().unwrap();
                panic!("poison queue for test");
            })
            .join()
            .is_err()
        );
        incoming
            .send(NetEvent::Note("must not bypass queue".into()))
            .unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| channels.try_recv_event()))
                .is_err()
        );
    }

    use super::*;

    #[test]
    fn netmsg_roundtrips() {
        let msg = NetMsg::BroadcastInput {
            server_frame: 40,
            origin_frame: 41,
            target_frame: 42,
            input: PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
        };
        let bytes = encode_msg(&msg);
        let back = decode_msg(&bytes).expect("decode");
        match back {
            NetMsg::BroadcastInput {
                server_frame,
                origin_frame,
                target_frame,
                input,
            } => {
                assert_eq!(server_frame, 40);
                assert_eq!(origin_frame, 41);
                assert_eq!(target_frame, 42);
                assert_eq!(input.player_id, PlayerId(2));
                assert!(matches!(input.command, PlayerCommand::CrouchDown));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn hello_welcome_roundtrips() {
        let hello = NetMsg::Hello {
            protocol_version: NET_PROTOCOL_VERSION,
            nickname: "alice".into(),
            browser_auth: None,
        };
        let welcome = NetMsg::Welcome {
            your_seat: PlayerId(2),
            session_id: MultiplayerSessionId([7; 32]),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 42,
            sim_config: crate::engine::SimConfig::default(),
            speech_timing_locale: Some("en-US".into()),
            host_nickname: "host".into(),
        };
        let h = decode_msg(&encode_msg(&hello)).unwrap();
        let w = decode_msg(&encode_msg(&welcome)).unwrap();
        match (h, w) {
            (
                NetMsg::Hello {
                    protocol_version,
                    nickname,
                    browser_auth,
                },
                NetMsg::Welcome {
                    your_seat,
                    session_id,
                    mission_id,
                    mission_seed,
                    sim_config,
                    speech_timing_locale,
                    host_nickname,
                },
            ) => {
                assert_eq!(protocol_version, NET_PROTOCOL_VERSION);
                assert_eq!(nickname, "alice");
                assert!(browser_auth.is_none());
                assert_eq!(your_seat, PlayerId(2));
                assert_eq!(session_id, MultiplayerSessionId([7; 32]));
                assert_eq!(mission_id, "Dem_Lei_MP");
                assert_eq!(mission_seed, 42);
                assert_eq!(sim_config, crate::engine::SimConfig::default());
                assert_eq!(speech_timing_locale.as_deref(), Some("en-US"));
                assert_eq!(host_nickname, "host");
            }
            _ => panic!("wrong variants"),
        }
    }

    #[test]
    fn distributed_mod_admission_messages_roundtrip() {
        let offer = DistributedModOffer {
            schema_version: 1,
            full_mod_sha256: [1; 32],
            spellforge_package_sha256: Some([2; 32]),
            spellforge_vm_abi: Some("spellforge-v1-sha256:test".into()),
            encoded_bytes: 1234,
            mission_basename: "Mission".into(),
            mission_rhm_entry: "Data/Levels/Mission.rhm".into(),
            map_filename: "Map".into(),
            title: "Title".into(),
            claimed_author: "Author".into(),
            version: "1".into(),
            source_url: "https://example.invalid".into(),
            license: "CC0-1.0".into(),
            host_endpoint_id: "endpoint-key".into(),
        };
        offer.validate().unwrap();
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::ContentOffer {
                offer: offer.clone()
            }))
            .unwrap(),
            NetMsg::ContentOffer { offer: decoded } if decoded == offer
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::ContentChunk(ContentChunk {
                full_mod_sha256: [1; 32],
                offset: 7,
                total_bytes: 10,
                bytes: vec![8, 9, 10],
            })))
            .unwrap(),
            NetMsg::ContentChunk(ContentChunk { offset: 7, bytes, .. }) if bytes == [8, 9, 10]
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::ContentReady {
                full_mod_sha256: [1; 32]
            }))
            .unwrap(),
            NetMsg::ContentReady { full_mod_sha256 } if full_mod_sha256 == [1; 32]
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::ContentPrepared {
                full_mod_sha256: [1; 32]
            }))
            .unwrap(),
            NetMsg::ContentPrepared { full_mod_sha256 } if full_mod_sha256 == [1; 32]
        ));

        for unsafe_license in [
            "CC0\nFull-mod SHA-256: fake",
            " padded",
            "padded ",
            "CC0\u{202e}fake",
            "CC0\u{2066}fake",
            "CC0\u{feff}fake",
        ] {
            let mut spoofed = offer.clone();
            spoofed.license = unsafe_license.into();
            assert!(spoofed.validate().is_err(), "accepted {unsafe_license:?}");
        }
    }

    #[test]
    fn safe_display_text_rejects_formatting_and_invisible_spoof_classes() {
        for character in [
            // Bidirectional controls.
            '\u{061c}',
            '\u{200e}',
            '\u{200f}',
            '\u{202a}',
            '\u{202e}',
            '\u{2066}',
            '\u{2069}',
            // Other Unicode Default_Ignorable_Code_Point classes.
            '\u{00ad}',
            '\u{034f}',
            '\u{180e}',
            '\u{200b}',
            '\u{2060}',
            '\u{3164}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{e0100}',
            // Layout-breaking whitespace and a visible-as-blank glyph.
            '\u{00a0}',
            '\u{2028}',
            '\u{2800}',
        ] {
            let value = format!("safe{character}spoof");
            assert!(
                validate_safe_display_text("test", &value, 128).is_err(),
                "accepted U+{:04X}",
                character as u32
            );
        }
        assert!(validate_safe_display_text("test", "safe metadata", 128).is_ok());
    }

    #[test]
    fn bounded_diagnostics_escape_spoofs_and_enforce_utf8_byte_limits() {
        let diagnostic = bounded_safe_diagnostic("  host\nsaid \u{202e}no  ", 128);
        assert_eq!(diagnostic, r"host\u{a}said \u{202e}no");
        assert!(validate_safe_display_text("diagnostic", &diagnostic, 128).is_ok());

        let bounded = bounded_safe_diagnostic(&"🦊".repeat(1_024), 63);
        assert!(bounded.len() <= 63);
        assert!(bounded.ends_with('…'));
        assert!(bounded.is_char_boundary(bounded.len()));
        assert!(validate_safe_display_text("diagnostic", &bounded, 63).is_ok());
    }

    #[test]
    fn content_rejection_channel_never_emits_an_unsafe_or_oversized_reason() {
        let (channels, _incoming, outgoing, _cursor, _snapshot) = NetChannels::new();
        channels.reject_content([7; 32], format!("host\n{}", "🦊".repeat(1_024)));
        let NetOutbound::ContentReject(ContentReject {
            full_mod_sha256,
            reason,
        }) = outgoing.recv().expect("content rejection")
        else {
            panic!("content rejection helper emitted the wrong outbound message");
        };
        assert_eq!(full_mod_sha256, [7; 32]);
        assert!(reason.contains(r"\u{a}"));
        assert!(reason.len() <= MAX_REJECT_REASON_BYTES);
        assert!(
            validate_safe_display_text(
                "multiplayer rejection reason",
                &reason,
                MAX_REJECT_REASON_BYTES
            )
            .is_ok()
        );
    }

    #[test]
    fn modal_proposal_and_decision_roundtrip_with_exact_identity() {
        let instance = ModalInstanceId {
            session_id: MultiplayerSessionId([9; 32]),
            opened_frame: 120,
            occurrence: 3,
        };
        let kind = ModalKind::Dialog { dialog_id: 44 };
        let proposal = decode_msg(&encode_msg(&NetMsg::ModalProposal(ModalProposal {
            instance,
            kind: kind.clone(),
            result: DialogResult::Aborted,
            requested_frame: 123,
        })))
        .expect("decode proposal");
        let decision = decode_msg(&encode_msg(&NetMsg::ModalDecision(ModalDecision {
            instance,
            kind: kind.clone(),
            result: DialogResult::Completed,
            decision_frame: 125,
        })))
        .expect("decode decision");

        assert!(matches!(
            proposal,
            NetMsg::ModalProposal(ModalProposal {
                instance: decoded,
                kind: ModalKind::Dialog { dialog_id: 44 },
                result: DialogResult::Aborted,
                requested_frame: 123,
            }) if decoded == instance
        ));
        assert!(matches!(
            decision,
            NetMsg::ModalDecision(ModalDecision {
                instance: decoded,
                kind: ModalKind::Dialog { dialog_id: 44 },
                result: DialogResult::Completed,
                decision_frame: 125,
            }) if decoded == instance
        ));
    }

    #[test]
    fn coop_pause_decision_roundtrips_through_wire_codec() {
        let decision = CoopPauseDecision {
            decision_id: 7,
            frame: 512,
            paused: true,
        };
        let decoded = decode_msg(&encode_msg(&NetMsg::CoopPauseDecision(decision)))
            .expect("decode coop pause decision");
        assert!(matches!(
            decoded,
            NetMsg::CoopPauseDecision(CoopPauseDecision {
                decision_id: 7,
                frame: 512,
                paused: true,
            })
        ));
    }

    #[test]
    fn coop_pause_ack_roundtrips_through_wire_codec() {
        let ack = CoopPauseAck {
            decision_id: 7,
            frame: 512,
        };
        let decoded =
            decode_msg(&encode_msg(&NetMsg::CoopPauseAck(ack))).expect("decode coop pause ack");
        assert!(matches!(
            decoded,
            NetMsg::CoopPauseAck(CoopPauseAck {
                decision_id: 7,
                frame: 512,
            })
        ));
    }

    #[test]
    fn modal_instances_are_stable_until_completed_and_session_bound() {
        let (channels, _incoming, _outgoing, _cursor, _snapshot) = NetChannels::new();
        let session = MultiplayerSessionId([3; 32]);
        channels.install_session_id(session).unwrap();
        channels.publish_frame(17);
        let kind = ModalKind::SherwoodReport;

        channels
            .modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let first = channels.open_modal_instance(&kind).unwrap();
        assert_eq!(channels.open_modal_instance(&kind).unwrap(), first);
        channels.complete_modal_instance(&kind, first).unwrap();
        channels.publish_frame(20);
        channels
            .modal_effect_admission()
            .admit(std::slice::from_ref(&kind))
            .unwrap();
        let second = channels.open_modal_instance(&kind).unwrap();

        assert_eq!(first.session_id, session);
        assert_eq!(first.opened_frame, 17);
        assert_eq!(first.occurrence, 1);
        assert_eq!(second.opened_frame, 20);
        assert_eq!(second.occurrence, 2);
        assert_ne!(first, second);
        assert!(
            channels
                .install_session_id(MultiplayerSessionId([4; 32]))
                .is_err()
        );
    }

    #[test]
    fn decode_rejects_unsafe_rejection_and_note_text() {
        for message in [
            NetMsg::Reject {
                reason: "trusted\u{202e}failure".into(),
            },
            NetMsg::ContentReject(ContentReject {
                full_mod_sha256: [1; 32],
                reason: "padded ".into(),
            }),
            NetMsg::Note("line\nspoof".into()),
        ] {
            assert!(decode_msg(&encode_msg(&message)).is_err());
        }
        let oversized = NetMsg::ContentReject(ContentReject {
            full_mod_sha256: [1; 32],
            reason: "x".repeat(MAX_REJECT_REASON_BYTES + 1),
        });
        assert!(decode_msg(&encode_msg(&oversized)).is_err());
    }

    #[test]
    fn snapshot_reconnect_directive_roundtrips() {
        let reconnect = decode_msg(&encode_msg(&NetMsg::ReconnectRequired {
            reason: "rollback horizon".to_string(),
        }))
        .expect("decode reconnect directive");
        assert!(matches!(
            reconnect,
            NetMsg::ReconnectRequired { reason } if reason == "rollback horizon"
        ));
    }

    #[test]
    fn snapshot_transition_roundtrips_exact_bytes() {
        let id = SnapshotTransitionId {
            session_id: MultiplayerSessionId([8; 32]),
            sequence: 3,
        };
        let bytes = vec![0, 1, 2, 3, 254, 255];
        let state_hash = 0xDEAD_BEEF_CAFE;
        let decoded = decode_msg(&encode_msg(&NetMsg::PrepareSnapshotTransition {
            id,
            payload: SnapshotTransitionPayload::Save {
                mission_id: 42,
                save_bytes: bytes.clone(),
                state_hash,
            },
        }))
        .expect("decode snapshot transition");
        assert!(matches!(
            decoded,
            NetMsg::PrepareSnapshotTransition {
                id: decoded_id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id: 42,
                    save_bytes,
                    state_hash: decoded_hash,
                },
            } if decoded_id == id && save_bytes == bytes && decoded_hash == state_hash
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::SnapshotTransitionReady { id })).unwrap(),
            NetMsg::SnapshotTransitionReady { id: decoded_id } if decoded_id == id
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::CommitSnapshotTransition { id })).unwrap(),
            NetMsg::CommitSnapshotTransition { id: decoded_id } if decoded_id == id
        ));
    }

    #[test]
    fn host_transition_api_queues_exact_save_and_campaign_bytes() {
        let (channels, _incoming, outgoing, _cursor, _snapshot) = NetChannels::new();
        let session_id = MultiplayerSessionId([11; 32]);
        channels.install_session_id(session_id).unwrap();

        let save_bytes = vec![9, 8, 7, 6];
        let save_hash = 0x1234_5678_9ABC_DEF0;
        let save_id = channels
            .begin_snapshot_transition(41, save_bytes.clone(), save_hash)
            .unwrap();
        assert_eq!(save_id.sequence, 1);
        assert!(matches!(
            outgoing.recv().unwrap(),
            NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id: 41,
                    save_bytes: actual,
                    state_hash: actual_hash,
                },
            } if id == save_id && actual == save_bytes && actual_hash == save_hash
        ));

        let engine_bytes = vec![1, 3, 3, 7];
        let exit_hash = 0x0FED_CBA9_8765_4321;
        let exit_id = channels
            .begin_campaign_exit_transition(
                crate::game_operation::GameCode::LevelInterrupted,
                engine_bytes.clone(),
                exit_hash,
            )
            .unwrap();
        assert_eq!(exit_id.sequence, 2);
        assert!(matches!(
            outgoing.recv().unwrap(),
            NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::CampaignExit {
                    exit_code: crate::game_operation::GameCode::LevelInterrupted,
                    engine_bytes: actual,
                    state_hash: actual_hash,
                },
            } if id == exit_id && actual == engine_bytes && actual_hash == exit_hash
        ));
    }

    #[test]
    fn decode_rejects_unsafe_or_oversized_wire_strings() {
        for nickname in ["", " padded", "bidi\u{202e}name"] {
            let encoded = encode_msg(&NetMsg::Hello {
                protocol_version: NET_PROTOCOL_VERSION,
                nickname: nickname.to_string(),
                browser_auth: None,
            });
            assert!(decode_msg(&encoded).is_err());
        }
        let encoded = encode_msg(&NetMsg::Note("x".repeat(MAX_NOTE_BYTES + 1)));
        assert!(decode_msg(&encoded).is_err());
    }

    #[test]
    fn browser_seat_proof_is_domain_and_endpoint_bound() {
        const DOMAIN: &[u8] = b"robinhood/browser-seat-proof/v1\0";
        let proof = browser_seat_proof_message([1; 32], [2; 32], [3; 32]);
        assert_eq!(proof.len(), DOMAIN.len() + 96);
        assert_eq!(&proof[..DOMAIN.len()], DOMAIN);
        assert_eq!(&proof[DOMAIN.len()..DOMAIN.len() + 32], &[1; 32]);
        assert_eq!(&proof[DOMAIN.len() + 32..DOMAIN.len() + 64], &[2; 32]);
        assert_eq!(&proof[DOMAIN.len() + 64..], &[3; 32]);
        assert_ne!(proof, browser_seat_proof_message([9; 32], [2; 32], [3; 32]));
        assert_ne!(proof, browser_seat_proof_message([1; 32], [9; 32], [3; 32]));
        assert_ne!(proof, browser_seat_proof_message([1; 32], [2; 32], [9; 32]));
    }

    #[test]
    fn quit_updates_roundtrip_the_resolved_difficulty() {
        let msg = NetMsg::Input {
            origin_frame: 73,
            command: PlayerCommand::ApplyQuitMissionUpdates {
                exit_code: crate::game_operation::GameCode::LevelSucceeded,
                difficulty: crate::player_profile::DifficultyLevel::Hard,
                completed_at_unix_seconds: None,
                campaign_run_nonce: Some(1),
            },
        };

        let decoded = decode_msg(&encode_msg(&msg)).expect("decode quit-update command");
        assert!(matches!(
            decoded,
            NetMsg::Input {
                origin_frame: 73,
                command: PlayerCommand::ApplyQuitMissionUpdates {
                    exit_code: crate::game_operation::GameCode::LevelSucceeded,
                    difficulty: crate::player_profile::DifficultyLevel::Hard,
                    completed_at_unix_seconds: None,
                    campaign_run_nonce: Some(1),
                },
            }
        ));
    }

    #[test]
    fn welcome_roundtrips_host_authoritative_custom_difficulty_rules() {
        let mut rules = crate::player_profile::DifficultyRules::MEDIUM;
        rules.enemy_fighting_percent = 175;
        rules.reaction_time_percent = 65;
        rules.legacy_level = crate::player_profile::LegacyDifficultyLevel::Hard;
        let sim_config = crate::engine::SimConfig {
            difficulty: crate::player_profile::DifficultyLevel::custom(rules).unwrap(),
            ..Default::default()
        };
        let msg = NetMsg::Welcome {
            your_seat: PlayerId(1),
            session_id: MultiplayerSessionId([19; 32]),
            mission_id: "custom".to_owned(),
            mission_seed: 19,
            sim_config,
            speech_timing_locale: Some("en-US".to_owned()),
            host_nickname: "host".to_owned(),
        };

        let decoded = decode_msg(&encode_msg(&msg)).expect("decode custom Welcome");
        assert!(matches!(
            decoded,
            NetMsg::Welcome {
                sim_config: decoded_config,
                speech_timing_locale: Some(locale),
                ..
            } if decoded_config == sim_config && locale == "en-US"
        ));
    }

    #[test]
    fn welcome_rejects_invalid_host_difficulty_rules() {
        let mut rules = crate::player_profile::DifficultyRules::MEDIUM;
        rules.enemy_fighting_percent = 0;
        // Construct the malformed wire value directly to verify the network
        // boundary; ordinary callers must use `DifficultyLevel::custom`.
        let sim_config = crate::engine::SimConfig {
            difficulty: crate::player_profile::DifficultyLevel::Custom(rules),
            ..Default::default()
        };
        let message = NetMsg::Welcome {
            your_seat: PlayerId(1),
            session_id: MultiplayerSessionId([1; 32]),
            mission_id: "invalid".to_owned(),
            mission_seed: 1,
            sim_config,
            speech_timing_locale: None,
            host_nickname: "host".to_owned(),
        };

        let error = decode_msg(&encode_msg(&message)).unwrap_err();
        assert!(error.contains("enemy_fighting_percent"));
    }

    #[test]
    fn resolved_drop_ale_route_roundtrips_over_bitcode_wire() {
        let route = crate::gate::RecordedGatePath {
            source_sector: crate::sector::SectorNumber::new(133),
            source_sector_index: crate::fast_find_grid::SectorIndex::new(57),
            source_layer: 11,
            outcome: crate::gate::RecordedGateOutcome::Success(vec![crate::gate::GatePathStep {
                door_index: crate::gate::DoorIndex::new(7).expect("valid door index"),
                direct: false,
            }]),
        };
        let msg = NetMsg::Input {
            origin_frame: 35_283,
            command: PlayerCommand::DropAleAt {
                actor: crate::element::EntityId::Pc(crate::entity_id::PcId(36)),
                target_pos: crate::coordinates::MapPoint::new(778.0, 1714.0),
                running: false,
                already_authorized: true,
                goal_override: Some((crate::sector::SectorNumber::new(0), 0)),
                goal_sector_index_override: crate::fast_find_grid::SectorIndex::new(0),
                recorded_gate_path: Some(route.clone()),
            },
        };

        let decoded = decode_msg(&encode_msg(&msg)).expect("decode resolved DropAle command");
        let NetMsg::Input {
            origin_frame: 35_283,
            command:
                PlayerCommand::DropAleAt {
                    actor,
                    target_pos,
                    running: false,
                    already_authorized: true,
                    goal_override: Some((goal_sector, 0)),
                    goal_sector_index_override,
                    recorded_gate_path: Some(decoded_route),
                },
        } = decoded
        else {
            panic!("resolved DropAle command must survive bitcode wire round-trip");
        };
        assert_eq!(
            actor,
            crate::element::EntityId::Pc(crate::entity_id::PcId(36))
        );
        assert_eq!(target_pos.x.to_bits(), 778.0_f32.to_bits());
        assert_eq!(target_pos.y.to_bits(), 1714.0_f32.to_bits());
        assert_eq!(goal_sector, crate::sector::SectorNumber::new(0));
        assert_eq!(
            goal_sector_index_override,
            crate::fast_find_grid::SectorIndex::new(0)
        );
        assert_eq!(decoded_route, route);
    }
}
