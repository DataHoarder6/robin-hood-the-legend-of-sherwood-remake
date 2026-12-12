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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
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

/// Shared encoded initial-state snapshot offered by the host to joining peers.
///
/// The slot holds only the last actually-encoded `(frame, bytes)` pair, so a
/// reader always gets a consistent pair and an encode is never performed
/// while this mutex is held. Per-tick freshness is tracked separately by
/// [`InitialSnapshotSignal`]; see [`NetChannels::mark_initial_snapshot_dirty`].
pub type InitialSnapshot = Arc<Mutex<Option<(u32, Vec<u8>)>>>;

/// Shared SHA-256 identity of the host mission's sealed `LevelAssets`
/// (see `LevelAssets::assets_digest`), published once per mission by the
/// game loop next to the first snapshot publish and carried on every
/// `InitialSnapshot`. Sibling of [`InitialSnapshot`] rather than part of
/// its `(frame, bytes)` pair: the digest is mission-constant while the
/// encoded pair is re-encoded per joining peer, so the pair's type and
/// its lazy-encode protocol stay unchanged. `None` until sealed; wire
/// sends refuse to proceed unsealed instead of inventing a digest.
pub type AssetsDigestSlot = Arc<Mutex<Option<[u8; 32]>>>;

/// Lazy-encode signal shared between the host game loop (the only engine
/// owner, hence the only writer) and transport handshake threads (readers).
///
/// Ownership trace: the game loop calls
/// [`NetChannels::mark_initial_snapshot_dirty`] once per advancing tick with
/// its live `&Engine`; a handshake reader therefore cannot encode on demand
/// itself without an engine clone per tick. Instead the reader bumps
/// `requested_generation`, the game loop encodes exactly once on its next
/// mark (outside the snapshot mutex), and the reader polls
/// [`Self::snapshot_ready`]. No reader ever waits on the engine, and no tick
/// encodes unless a join or reconnect actually asked for a snapshot.
#[derive(Debug)]
pub struct InitialSnapshotSignal {
    /// Latest frame marked by the game loop but not necessarily encoded.
    /// `u32::MAX` means no writer has marked yet (pre-startup or a
    /// transport-only test context with no game loop attached).
    dirty_frame: AtomicU32,
    /// Bumped by every handshake that wants a freshly encoded snapshot.
    requested_generation: AtomicU64,
    /// Highest generation an encode (or an eager publish) has satisfied.
    satisfied_generation: AtomicU64,
    /// Mutation generation of the engine state at `dirty_frame`, bumped by
    /// the game loop when the engine mutates at an already-marked frame
    /// outside a tick transition (explicit invalidation, or the start of
    /// an eager re-anchor encode). Frame numbers alone cannot identify
    /// snapshot state: the engine can change while stamped at the same
    /// frame (post-initialization at frame 0, restore/step landings), so
    /// a later joiner must not be fast-path served bytes encoded before
    /// such a mutation merely because `encoded_frame == dirty_frame`.
    engine_generation: AtomicU64,
    /// `engine_generation` value the currently stored encoded pair was
    /// captured at. `u64::MAX` until the first encode through this signal.
    encoded_generation: AtomicU64,
    /// Diagnostic counter: real encodes performed through `NetChannels`.
    encode_count: AtomicU64,
}

impl Default for InitialSnapshotSignal {
    fn default() -> Self {
        Self {
            dirty_frame: AtomicU32::new(u32::MAX),
            requested_generation: AtomicU64::new(0),
            satisfied_generation: AtomicU64::new(0),
            engine_generation: AtomicU64::new(0),
            encoded_generation: AtomicU64::new(u64::MAX),
            encode_count: AtomicU64::new(0),
        }
    }
}

impl InitialSnapshotSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handshake side: ask the game loop for a snapshot encoded at its next
    /// mark. Returns the generation the caller should wait on.
    pub fn request_encode(&self) -> u64 {
        self.requested_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Declare that the engine mutated at the currently marked frame since
    /// the stored pair was encoded. The next mark that services a request
    /// re-encodes once instead of reusing the stale slot, and readers stop
    /// fast-path serving the slot until then. Returns the new generation.
    pub fn note_engine_mutated(&self) -> u64 {
        self.engine_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Whether the stored encoded pair was captured at the current engine
    /// mutation generation (no declared same-frame mutation since).
    pub fn encoded_is_current(&self) -> bool {
        self.encoded_generation.load(Ordering::Acquire)
            == self.engine_generation.load(Ordering::Acquire)
    }

    /// Whether the encoded slot identified by `encoded_frame` may be sent to
    /// a handshake waiting on `generation` without waiting any longer.
    pub fn snapshot_ready(&self, generation: u64, encoded_frame: Option<u32>) -> bool {
        if self.satisfied_generation.load(Ordering::Acquire) >= generation {
            return true;
        }
        match (self.dirty_frame(), encoded_frame) {
            // No writer has ever marked: there is no game loop to encode
            // (legacy/test contexts), so never block the handshake on one.
            (None, _) => true,
            // Encoded pair already matches the latest marked game state
            // at the current mutation generation (e.g. the host is paused
            // at that frame with no same-frame mutation since the encode):
            // sending it is exact. A declared mutation at this frame makes
            // the pair stale even though the frame number still matches.
            (Some(dirty), Some(encoded)) => encoded == dirty && self.encoded_is_current(),
            (Some(_), None) => false,
        }
    }

    pub fn dirty_frame(&self) -> Option<u32> {
        let frame = self.dirty_frame.load(Ordering::Acquire);
        (frame != u32::MAX).then_some(frame)
    }

    pub fn encode_count(&self) -> u64 {
        self.encode_count.load(Ordering::Relaxed)
    }

    fn note_encode(&self) {
        self.encode_count.fetch_add(1, Ordering::Relaxed);
    }

    fn mark_dirty(&self, frame: u32) {
        self.dirty_frame.store(frame, Ordering::Release);
    }

    /// True while an unsatisfied handshake request is outstanding.
    fn encode_requested(&self) -> bool {
        self.requested_generation.load(Ordering::Acquire)
            > self.satisfied_generation.load(Ordering::Acquire)
    }

    fn satisfy_requests(&self) {
        self.satisfied_generation.store(
            self.requested_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
    }
}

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
#[derive(Clone, Debug, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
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
    /// Fresh, unpredictable host nonce for this one offer, generated by the
    /// host at send time. The client answers it with a possession proof over
    /// the canonical package bytes (see [`content_possession_proof`]), so a
    /// peer cannot claim a complete cached download it never received. The
    /// nonce is ephemeral transport state, not offer identity: locally
    /// reconstructed offers carry `[0; 16]` and equality ignores this field
    /// (see the manual `PartialEq` below), because the same content is
    /// re-offered under a new nonce on every connection.
    pub possession_nonce: [u8; 16],
}

/// Offer identity is every field except the ephemeral possession nonce: the
/// host re-offers identical content under a fresh nonce per connection, and
/// locally reconstructed offers carry a zero nonce, so neither may read as a
/// content change.
impl PartialEq for DistributedModOffer {
    fn eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.full_mod_sha256 == other.full_mod_sha256
            && self.spellforge_package_sha256 == other.spellforge_package_sha256
            && self.spellforge_vm_abi == other.spellforge_vm_abi
            && self.encoded_bytes == other.encoded_bytes
            && self.mission_basename == other.mission_basename
            && self.mission_rhm_entry == other.mission_rhm_entry
            && self.map_filename == other.map_filename
            && self.title == other.title
            && self.claimed_author == other.claimed_author
            && self.version == other.version
            && self.source_url == other.source_url
            && self.license == other.license
            && self.host_endpoint_id == other.host_endpoint_id
    }
}

impl Eq for DistributedModOffer {}

/// Domain separator for the content-possession digest, distinct from the
/// plain full-mod SHA-256 so the possession digest cannot be derived from
/// the public offer hash.
const CONTENT_POSSESSION_DOMAIN: &[u8] = b"robinhood/content-possession/v1\0";
/// Domain separator for the per-offer possession proof.
const CONTENT_POSSESSION_PROOF_DOMAIN: &[u8] = b"robinhood/content-possession-proof/v1\0";

/// Digest of the canonical encoded package bytes, domain-separated from the
/// plain full-mod SHA-256. Only a peer that actually holds the bytes can
/// compute this; knowing `full_mod_sha256` from the offer is not enough.
pub fn content_possession_digest(encoded: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(CONTENT_POSSESSION_DOMAIN);
    hasher.update((encoded.len() as u64).to_le_bytes());
    hasher.update(encoded);
    hasher.finalize().into()
}

/// Answer one offer's fresh nonce from a previously published possession
/// digest. This is the reconnect shape: the digest is computed once when the
/// content was validated, and each new nonce gets a fresh proof.
pub fn content_possession_proof_for_digest(
    digest: &[u8; 32],
    possession_nonce: &[u8; 16],
) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(CONTENT_POSSESSION_PROOF_DOMAIN);
    hasher.update(digest);
    hasher.update(possession_nonce);
    hasher.finalize().into()
}

/// Possession proof for one offer nonce over the full canonical encoded
/// package: `SHA256(proof-domain || SHA256(possession-domain || len || bytes)
/// || nonce)`. Binding the proof to the fresh nonce makes a proof captured
/// from an earlier offer useless against this one.
pub fn content_possession_proof(possession_nonce: &[u8; 16], encoded: &[u8]) -> [u8; 32] {
    content_possession_proof_for_digest(&content_possession_digest(encoded), possession_nonce)
}

/// Whether `possession_proof` answers `possession_nonce` for exactly these
/// canonical bytes. Compared in constant time over the proof bytes.
pub fn verify_content_possession(
    possession_nonce: &[u8; 16],
    encoded: &[u8],
    possession_proof: &[u8; 32],
) -> bool {
    let expected = content_possession_proof(possession_nonce, encoded);
    let mut difference = 0u8;
    for (actual, expected) in possession_proof.iter().zip(expected.iter()) {
        difference |= actual ^ expected;
    }
    difference == 0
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
///
/// Neither variant carries an assets digest, deliberately: a transition
/// continues an already-admitted session whose participants passed the
/// assets gate on the mission's `InitialSnapshot`, and the next mission
/// re-gates on its own `InitialSnapshot` after the re-handshake that
/// follows the commit. The digest therefore rides `InitialSnapshot` only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub enum SnapshotTransitionPayload {
    Save {
        mission_id: u32,
        save_bytes: Vec<u8>,
    },
    CampaignExit {
        exit_code: crate::game_operation::GameCode,
        engine_bytes: Vec<u8>,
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
    /// `possession_proof` answers the offer's fresh nonce over the canonical
    /// bytes (see [`content_possession_proof`]); the host verifies it before
    /// seating this peer.
    ContentReady {
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
    },
    /// Client → server: full content was hash-verified and cached by the
    /// interactive lobby, but this connection must not claim a gameplay seat.
    /// Carries the same possession proof as [`NetMsg::ContentReady`]: this
    /// path writes the cache, so it crosses the same trust boundary.
    ContentPrepared {
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
    },
    /// Server → client: an understood opening request was rejected. A typed
    /// reason survives the relay path instead of becoming an opaque QUIC close.
    Reject { reason: String },
    /// Client → server: an input the client wants applied this tick,
    /// tagged with the sender's local frame at dispatch time.  The
    /// server uses `origin_frame` as a lower bound when assigning the
    /// shared target frame so a slightly-ahead client does not receive
    /// its own input in the past on localhost.
    Input {
        origin_frame: u32,
        command: PlayerCommand,
    },
    /// Server → all peers: a tagged input ready for engine dispatch
    /// at `target_frame`.
    BroadcastInput {
        /// Server/host sim frame observed when this input was stamped.
        server_frame: u32,
        /// Sender's local sim frame at dispatch time.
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
    /// `assets_digest` is the host's sealed `LevelAssets` identity (see
    /// `AssetsDigestSlot`); the client gates admission on it before any
    /// adoption. Wire change: requires a `NET_PROTOCOL_VERSION` bump.
    InitialSnapshot {
        frame: u32,
        engine_bytes: Vec<u8>,
        assets_digest: [u8; 32],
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
        assets_digest: [u8; 32],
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
        assets_digest: [u8; 32],
    },
    ReadyToSim {
        frame: u32,
    },
    ContentRequest(ContentRequest),
    ContentReject(ContentReject),
    ContentReady {
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
    },
    ContentPrepared {
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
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
    pub outgoing: Sender<NetOutbound>,
    pub incoming: Receiver<NetEvent>,
    pub deferred_events: Arc<Mutex<std::collections::VecDeque<NetEvent>>>,
    pub frame_cursor: FrameCursor,
    /// Latest encoded authoritative engine snapshot shared with
    /// newly-handshaking peers. Published eagerly at startup via
    /// [`Self::publish_startup_snapshot`], then refreshed lazily: the game
    /// loop marks frames via [`Self::mark_initial_snapshot_dirty`] and the
    /// server's handshake handler requests an encode, waits for it, and
    /// sends `NetMsg::InitialSnapshot` to each new peer after `Welcome`.
    pub initial_snapshot: InitialSnapshot,
    /// Sealed `LevelAssets` digest for this mission, sibling of
    /// `initial_snapshot`. Sealed once via [`Self::seal_level_assets`]
    /// before the first snapshot publish; every `InitialSnapshot` wire
    /// message then carries this exact value.
    pub assets_digest: AssetsDigestSlot,
    /// How many times a digest was actually computed through this bundle.
    /// Diagnostic seam proving the seal computes once per mission and
    /// per-tick publishes never recompute it.
    assets_digest_compute_count: AtomicU64,
    /// Lazy-encode coordination for `initial_snapshot`, shared with the
    /// transport so a handshake can request a fresh encode (see
    /// [`InitialSnapshotSignal`]).
    snapshot_signal: Arc<InitialSnapshotSignal>,
    /// Seats in this session's simulation, published by the host transport.
    session_seats: SessionSeats,
    modal_sync: Arc<Mutex<ModalSyncState>>,
    /// Host-only bounded barrier for cooperative-pause acknowledgements.
    coop_pause_barrier: Arc<Mutex<CoopPauseBarrier>>,
    next_transition_sequence: AtomicU64,
    command_worker_closed: AtomicBool,
    gameplay_input_enabled: AtomicBool,
}

impl NetChannels {
    /// Build the channels + cursor.  Returns `(NetChannels,
    /// incoming_tx, outgoing_rx, frame_cursor, snapshot_arc)`; the
    /// transport thread keeps the latter four.
    pub fn new() -> (
        Self,
        Sender<NetEvent>,
        Receiver<NetOutbound>,
        FrameCursor,
        InitialSnapshot,
    ) {
        let (out_tx, out_rx) = channel::<NetOutbound>();
        let (in_tx, in_rx) = channel::<NetEvent>();
        let cursor = new_frame_cursor();
        let snapshot = Arc::new(std::sync::Mutex::new(None));
        let assets_digest = Arc::new(std::sync::Mutex::new(None));
        let deferred_events = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let session_seats = SessionSeats::default();
        (
            Self {
                outgoing: out_tx,
                incoming: in_rx,
                deferred_events,
                frame_cursor: Arc::clone(&cursor),
                initial_snapshot: Arc::clone(&snapshot),
                assets_digest: Arc::clone(&assets_digest),
                assets_digest_compute_count: AtomicU64::new(0),
                snapshot_signal: Arc::new(InitialSnapshotSignal::default()),
                session_seats: session_seats.clone(),
                modal_sync: Arc::new(Mutex::new(ModalSyncState::new(session_seats))),
                coop_pause_barrier: Arc::new(Mutex::new(CoopPauseBarrier::new())),
                next_transition_sequence: AtomicU64::new(0),
                command_worker_closed: AtomicBool::new(false),
                gameplay_input_enabled: AtomicBool::new(true),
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

    /// The lazy-encode signal shared with the host transport. Handshake
    /// readers call [`InitialSnapshotSignal::request_encode`] on it; the
    /// game loop satisfies the request from
    /// [`Self::mark_initial_snapshot_dirty`] or an eager publish below.
    pub fn initial_snapshot_signal(&self) -> Arc<InitialSnapshotSignal> {
        Arc::clone(&self.snapshot_signal)
    }

    /// How many times this channel bundle has actually encoded a snapshot.
    /// Diagnostic seam for the lazy-publish tests and join-path logging.
    pub fn initial_snapshot_encode_count(&self) -> u64 {
        self.snapshot_signal.encode_count()
    }

    /// Seal this mission's assets digest: compute
    /// `LevelAssets::assets_digest` once, cache it in the slot, and return
    /// it. The Spellforge package identity parameter comes from the
    /// assembled assets' runtime package (`runtime.package().sha256`, the
    /// same stored hash the snapshot tape carries), or `None` when the
    /// mission has no Spellforge runtime. Later calls return the sealed
    /// value without recomputing — sealing is once per mission, and the
    /// game loop calls it at asset seal (after `Engine::new` completes,
    /// before the first snapshot publish), never per tick.
    pub fn seal_level_assets(&self, assets: &crate::engine::LevelAssets) -> [u8; 32] {
        {
            let slot = self
                .assets_digest
                .lock()
                .expect("multiplayer assets digest lock poisoned");
            if let Some(sealed) = *slot {
                return sealed;
            }
        }
        let spellforge_package_sha256 = assets
            .attachments
            .spellforge_runtime
            .as_ref()
            .map(|runtime| runtime.package().sha256);
        let digest = assets.assets_digest(spellforge_package_sha256);
        self.assets_digest_compute_count
            .fetch_add(1, Ordering::Relaxed);
        let mut slot = self
            .assets_digest
            .lock()
            .expect("multiplayer assets digest lock poisoned");
        // A concurrent first seal (impossible on the single game-loop
        // thread, but the slot is shared) keeps the first value sealed.
        *slot = Some(slot.unwrap_or(digest));
        (*slot).expect("assets digest slot populated by seal")
    }

    /// The sealed assets digest, or `None` before [`Self::seal_level_assets`].
    pub fn sealed_assets_digest(&self) -> Option<[u8; 32]> {
        *self
            .assets_digest
            .lock()
            .expect("multiplayer assets digest lock poisoned")
    }

    /// The digest slot itself, for the host transport's opening send
    /// (mirrors the `initial_snapshot` arc the transport already holds).
    pub fn assets_digest_slot(&self) -> AssetsDigestSlot {
        Arc::clone(&self.assets_digest)
    }

    /// How many times this bundle actually computed an assets digest.
    /// Diagnostic seam for the seal-once tests.
    pub fn assets_digest_compute_count(&self) -> u64 {
        self.assets_digest_compute_count.load(Ordering::Relaxed)
    }

    /// Encode outside the snapshot mutex (a handshake reader may be polling
    /// the slot), count the encode, then swap the pair in under a brief lock.
    fn encode_counted(&self, engine: &Engine) -> Vec<u8> {
        let started = std::time::Instant::now();
        let engine_bytes = engine.encode_native_snapshot();
        self.snapshot_signal.note_encode();
        tracing::debug!(
            bytes = engine_bytes.len(),
            encode_us = started.elapsed().as_micros() as u64,
            "multiplayer initial snapshot encoded"
        );
        engine_bytes
    }

    fn store_encoded_snapshot(&self, frame: u32, engine_bytes: Vec<u8>) {
        *self
            .initial_snapshot
            .lock()
            .expect("multiplayer initial snapshot lock poisoned") = Some((frame, engine_bytes));
        // Record the mutation generation this pair was captured at before
        // satisfying readers, so a satisfied reader never clones a pair the
        // signal still reports as stale. Readers that observe the new slot
        // frame before this store simply poll again (false negative).
        self.snapshot_signal.encoded_generation.store(
            self.snapshot_signal
                .engine_generation
                .load(Ordering::Acquire),
            Ordering::Release,
        );
        self.snapshot_signal.mark_dirty(frame);
        self.snapshot_signal.satisfy_requests();
    }

    /// Declare that the engine mutated at the currently marked frame since
    /// the stored snapshot was encoded (a boundary mutation outside a tick
    /// transition). The next [`Self::mark_initial_snapshot_dirty`] that
    /// services a pending request re-encodes exactly once even when the
    /// frame is unchanged, and handshake readers stop fast-path serving
    /// the stale pair in the meantime. No encode happens here.
    pub fn invalidate_initial_snapshot(&self) {
        self.snapshot_signal.note_engine_mutated();
    }

    /// Eagerly cache an initial-state snapshot the host will offer to every
    /// new peer that handshakes. Reserved for startup, manual-step and
    /// rollback-recovery boundaries that must hold the exact bytes
    /// immediately; the advancing-tick paths use
    /// [`Self::mark_initial_snapshot_dirty`] instead.
    pub fn set_initial_snapshot(&self, frame: u32, engine: &Engine) {
        // Invalidate the previous pair before the (lock-free) encode so a
        // handshake reader cannot fast-path serve it while the re-anchor
        // encode is in flight; the store below records the new generation.
        self.snapshot_signal.note_engine_mutated();
        let engine_bytes = self.encode_counted(engine);
        self.store_encoded_snapshot(frame, engine_bytes);
    }

    /// Eagerly re-anchor the slot after a same-frame stage only when the
    /// slot is not already stamped at `frame`. Returns whether it encoded.
    ///
    /// A stage that runs at an already-snapshotted frame (the graphical
    /// `PostInitialize` tail at startup is the production case) must not
    /// replace that frame's canonical bytes: the bootstrap publish already
    /// broadcast them to early joiners, and every adopter re-executes the
    /// stage as part of its transition out of the frame — the host's
    /// recorded frame-0 hash is the pre-stage (bootstrap) state. Replacing
    /// the slot under the same stamp served later joiners different bytes
    /// for the same frame and desynced them at the first hash checkpoint.
    /// Explicit restore/resync re-anchors use [`Self::set_initial_snapshot`]
    /// (with its reconnect-all protocol) instead of this guard.
    pub fn set_initial_snapshot_if_frame_changed(&self, frame: u32, engine: &Engine) -> bool {
        let already_at_frame = {
            let slot = self
                .initial_snapshot
                .lock()
                .expect("multiplayer initial snapshot lock poisoned");
            matches!(&*slot, Some((encoded_frame, _)) if *encoded_frame == frame)
        };
        if already_at_frame {
            return false;
        }
        self.set_initial_snapshot(frame, engine);
        true
    }

    /// Cheap per-tick successor to [`Self::set_initial_snapshot`]: record the
    /// frame (one atomic store) and encode only when a handshake has
    /// requested a snapshot ([`InitialSnapshotSignal::encode_requested`])
    /// and the slot is not already current at `frame` — current means the
    /// stamped frame matches *and* no same-frame mutation was declared
    /// since the encode ([`Self::invalidate_initial_snapshot`]). The encode
    /// runs on this (game-loop) thread outside the snapshot mutex, so the
    /// frame/bytes pair a reader clones is always the state at `frame`.
    /// Calling this on paused frames with the unchanged frame services a
    /// join during pause without re-encoding an already-current slot.
    pub fn mark_initial_snapshot_dirty(&self, frame: u32, engine: &Engine) {
        self.snapshot_signal.mark_dirty(frame);
        if !self.snapshot_signal.encode_requested() {
            return;
        }
        let already_current = {
            let slot = self
                .initial_snapshot
                .lock()
                .expect("multiplayer initial snapshot lock poisoned");
            matches!(&*slot, Some((encoded_frame, _)) if *encoded_frame == frame)
                && self.snapshot_signal.encoded_is_current()
        };
        if already_current {
            self.snapshot_signal.satisfy_requests();
            return;
        }
        let engine_bytes = self.encode_counted(engine);
        self.store_encoded_snapshot(frame, engine_bytes);
    }

    /// Required commands must reach the worker. A closed worker is not an idle
    /// connection and callers must propagate or explicitly report this failure.
    fn send_required(&self, command: NetOutbound) -> Result<(), String> {
        self.outgoing.send(command).map_err(|_| {
            self.command_worker_closed.store(true, Ordering::Release);
            "multiplayer transport worker is closed".to_string()
        })
    }

    /// Cache an authoritative host snapshot and push it to peers
    /// that already handshook before the cache was populated.
    pub fn publish_initial_snapshot(&self, frame: u32, engine: &Engine) -> Result<(), String> {
        // The wire message must carry the sealed assets digest; refuse
        // before encoding rather than send an invented identity. The game
        // loop seals at asset seal, before this first publish.
        let assets_digest = self.sealed_assets_digest().ok_or_else(|| {
            "multiplayer initial snapshot published before level assets were sealed".to_string()
        })?;
        // One encode, reused for both the handshake slot and the outbound
        // message so every recipient gets byte-identical state. Bump the
        // mutation generation first (as in `set_initial_snapshot`) so no
        // reader fast-path serves the previous pair during the encode.
        self.snapshot_signal.note_engine_mutated();
        let engine_bytes = self.encode_counted(engine);
        self.store_encoded_snapshot(frame, engine_bytes.clone());
        self.send_required(NetOutbound::InitialSnapshot {
            frame,
            engine_bytes,
            assets_digest,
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

    pub fn send_content_ready(
        &self,
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
    ) -> Result<(), String> {
        self.send_required(NetOutbound::ContentReady {
            full_mod_sha256,
            possession_proof,
        })
    }

    pub fn send_content_prepared(
        &self,
        full_mod_sha256: [u8; 32],
        possession_proof: [u8; 32],
    ) -> Result<(), String> {
        self.send_required(NetOutbound::ContentPrepared {
            full_mod_sha256,
            possession_proof,
        })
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
            return Ok(event);
        }
        self.incoming.try_recv()
    }

    /// Poll only the transport receiver.  Modal loops use this to
    /// avoid repeatedly re-reading their own deferred events.
    pub fn try_recv_transport_event(&self) -> Result<NetEvent, std::sync::mpsc::TryRecvError> {
        if self.command_worker_closed.load(Ordering::Acquire) {
            return Err(std::sync::mpsc::TryRecvError::Disconnected);
        }
        self.incoming.try_recv()
    }

    /// Push events back in front of the main game-loop drain.
    pub fn defer_events(&self, events: Vec<NetEvent>) {
        if events.is_empty() {
            return;
        }
        let mut deferred = self
            .deferred_events
            .lock()
            .expect("multiplayer deferred event queue poisoned");
        for event in events.into_iter().rev() {
            deferred.push_front(event);
        }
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
    pub fn set_gameplay_input_enabled(&self, enabled: bool) {
        self.gameplay_input_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Push a locally-produced [`PlayerCommand`] onto the wire.
    pub fn send_input(&self, cmd: PlayerCommand) -> Result<(), String> {
        if !self.gameplay_input_enabled.load(Ordering::Relaxed) {
            tracing::debug!("ignoring local gameplay input while multiplayer admission is pending");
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

    pub fn reconnect_for_snapshot(
        &self,
        player_id: PlayerId,
        reason: String,
    ) -> Result<(), String> {
        self.outgoing
            .send(NetOutbound::ReconnectForSnapshot { player_id, reason })
            .map_err(|_| "multiplayer snapshot reconnect channel is closed".to_string())
    }

    pub fn reconnect_all_for_snapshot(&self, reason: String) -> Result<(), String> {
        self.outgoing
            .send(NetOutbound::ReconnectAllForSnapshot { reason })
            .map_err(|_| "multiplayer snapshot reconnect channel is closed".to_string())
    }

    /// Begin a host-authoritative save/load transition. The payload is encoded
    /// by the caller exactly once and cloned unchanged to every peer.
    pub fn begin_snapshot_transition(
        &self,
        mission_id: u32,
        save_bytes: Vec<u8>,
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
            .send(NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id,
                    save_bytes,
                },
            })
            .map_err(|_| "multiplayer snapshot transition channel is closed".to_string())?;
        Ok(id)
    }

    pub fn begin_campaign_exit_transition(
        &self,
        exit_code: crate::game_operation::GameCode,
        engine_bytes: Vec<u8>,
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
            .send(NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::CampaignExit {
                    exit_code,
                    engine_bytes,
                },
            })
            .map_err(|_| "multiplayer campaign transition channel is closed".to_string())?;
        Ok(id)
    }

    pub fn acknowledge_snapshot_transition(&self, id: SnapshotTransitionId) -> Result<(), String> {
        self.outgoing
            .send(NetOutbound::SnapshotTransitionReady { id })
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
            // The assigned seat must lie inside the coop window the host
            // itself declared (and inside MAX_PLAYERS). `players == 1` is
            // the non-multiplayer default carried by legacy fixtures; a
            // production Welcome for an admitted peer always declares the
            // lobby's player count (>= 2), so the window check applies
            // whenever a real coop window is declared.
            let players = sim_config.coop.players;
            if usize::from(your_seat.0) >= crate::coop::MAX_PLAYERS
                || (players > 1 && your_seat.0 >= players)
            {
                return Err(format!(
                    "host assigned seat {} outside the {players}-player coop window",
                    your_seat.0
                ));
            }
            sim_config
                .validate()
                .map_err(|error| format!("host sent invalid simulation configuration: {error}"))?;
        }
        // BroadcastInput carries no coop context at decode time, so decode
        // enforces the absolute MAX_PLAYERS window here; the narrower
        // coop window is enforced at client admission (queue_input), which
        // knows the seat must be a current player.
        NetMsg::BroadcastInput { input, .. }
            if usize::from(input.player_id.0) >= crate::coop::MAX_PLAYERS =>
        {
            return Err(format!(
                "broadcast input player {} outside the maximum player window",
                input.player_id.0
            ));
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
        assert!(channels.send_content_ready([1; 32], [2; 32]).is_err());
        assert!(channels.send_content_prepared([1; 32], [2; 32]).is_err());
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
        channels.defer_events(vec![NetEvent::Note("older".into())]);
        channels.defer_events(vec![
            NetEvent::Note("first".into()),
            NetEvent::Note("second".into()),
        ]);
        drop(incoming);
        for expected in ["first", "second", "older", "transport"] {
            assert!(
                matches!(channels.try_recv_event(), Ok(NetEvent::Note(message)) if message == expected)
            );
        }
        assert!(matches!(
            channels.try_recv_event(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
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
            possession_nonce: [4; 16],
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
                full_mod_sha256: [1; 32],
                possession_proof: [3; 32]
            }))
            .unwrap(),
            NetMsg::ContentReady {
                full_mod_sha256,
                possession_proof
            } if full_mod_sha256 == [1; 32] && possession_proof == [3; 32]
        ));
        assert!(matches!(
            decode_msg(&encode_msg(&NetMsg::ContentPrepared {
                full_mod_sha256: [1; 32],
                possession_proof: [3; 32]
            }))
            .unwrap(),
            NetMsg::ContentPrepared {
                full_mod_sha256,
                possession_proof
            } if full_mod_sha256 == [1; 32] && possession_proof == [3; 32]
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
    fn content_possession_proof_binds_nonce_and_bytes_and_is_domain_separated() {
        use sha2::{Digest as _, Sha256};
        let encoded = b"canonical package bytes";
        let nonce = [7; 16];
        let proof = content_possession_proof(&nonce, encoded);
        assert!(verify_content_possession(&nonce, encoded, &proof));
        // The digest form used by reconnect agrees with the direct form.
        assert_eq!(
            proof,
            content_possession_proof_for_digest(&content_possession_digest(encoded), &nonce)
        );
        // A fresh nonce (next offer) or different bytes invalidate the proof:
        // replaying yesterday's proof against today's offer must fail.
        assert!(!verify_content_possession(&[8; 16], encoded, &proof));
        assert!(!verify_content_possession(
            &nonce,
            b"forged package bytes",
            &proof
        ));
        assert!(!verify_content_possession(&nonce, encoded, &[0; 32]));
        // Domain separation: neither digest nor proof is derivable from the
        // public plain SHA-256 of the bytes named in the offer.
        let plain: [u8; 32] = Sha256::digest(encoded).into();
        assert_ne!(content_possession_digest(encoded), plain);
        assert_ne!(proof, plain);
    }

    #[test]
    fn offer_equality_ignores_the_ephemeral_possession_nonce() {
        let offer = DistributedModOffer {
            schema_version: 1,
            full_mod_sha256: [1; 32],
            spellforge_package_sha256: None,
            spellforge_vm_abi: None,
            encoded_bytes: 4,
            mission_basename: "Mission".into(),
            mission_rhm_entry: "Data/Levels/Mission.rhm".into(),
            map_filename: "Mission".into(),
            title: "Mission".into(),
            claimed_author: "Author".into(),
            version: "1".into(),
            source_url: "https://example.invalid".into(),
            license: "CC0-1.0".into(),
            host_endpoint_id: "endpoint-key".into(),
            possession_nonce: [4; 16],
        };
        let mut same_content = offer.clone();
        same_content.possession_nonce = [9; 16];
        assert_eq!(offer, same_content, "a fresh nonce is not a content change");
        same_content.title = "Other".into();
        assert_ne!(offer, same_content, "content fields still decide equality");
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
        let decoded = decode_msg(&encode_msg(&NetMsg::PrepareSnapshotTransition {
            id,
            payload: SnapshotTransitionPayload::Save {
                mission_id: 42,
                save_bytes: bytes.clone(),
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
                },
            } if decoded_id == id && save_bytes == bytes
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
        let save_id = channels
            .begin_snapshot_transition(41, save_bytes.clone())
            .unwrap();
        assert_eq!(save_id.sequence, 1);
        assert!(matches!(
            outgoing.recv().unwrap(),
            NetOutbound::BeginSnapshotTransition {
                id,
                payload: SnapshotTransitionPayload::Save {
                    mission_id: 41,
                    save_bytes: actual,
                },
            } if id == save_id && actual == save_bytes
        ));

        let engine_bytes = vec![1, 3, 3, 7];
        let exit_id = channels
            .begin_campaign_exit_transition(
                crate::game_operation::GameCode::LevelInterrupted,
                engine_bytes.clone(),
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
                },
            } if id == exit_id && actual == engine_bytes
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
    fn decode_rejects_welcome_seat_and_broadcast_input_outside_coop_window() {
        // Welcome carries coop rules: your_seat must lie inside
        // 0..coop.players (and inside MAX_PLAYERS).
        let mut sim_config = crate::engine::SimConfig::default();
        sim_config.coop.players = 2;
        let welcome = |your_seat: PlayerId| NetMsg::Welcome {
            your_seat,
            session_id: MultiplayerSessionId([3; 32]),
            mission_id: "Dem_Lei_MP".into(),
            mission_seed: 7,
            sim_config: sim_config.clone(),
            speech_timing_locale: None,
            host_nickname: "host".into(),
        };
        assert!(decode_msg(&encode_msg(&welcome(PlayerId(1)))).is_ok());
        assert!(
            decode_msg(&encode_msg(&welcome(PlayerId(2)))).is_err(),
            "seat 2 is outside a 2-player coop window"
        );
        assert!(
            decode_msg(&encode_msg(&welcome(PlayerId(5)))).is_err(),
            "seat 5 exceeds MAX_PLAYERS"
        );
        // BroadcastInput has no coop context at decode time, so decode
        // enforces the absolute MAX_PLAYERS window; the narrower
        // coop window is enforced at client admission (queue_input).
        let broadcast = |player_id: PlayerId| NetMsg::BroadcastInput {
            server_frame: 10,
            origin_frame: 10,
            target_frame: 12,
            input: PlayerInput::new(player_id, PlayerCommand::CrouchDown),
        };
        assert!(decode_msg(&encode_msg(&broadcast(PlayerId(4)))).is_ok());
        assert!(
            decode_msg(&encode_msg(&broadcast(PlayerId(5)))).is_err(),
            "player 5 is outside the MAX_PLAYERS window"
        );
        assert!(
            decode_msg(&encode_msg(&broadcast(PlayerId(99)))).is_err(),
            "player 99 is outside the MAX_PLAYERS window"
        );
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

    #[test]
    fn per_tick_dirty_marks_encode_only_when_a_handshake_requests() {
        let (engine, _assets) = crate::test_support::fresh_engine();
        let (net, _incoming, _outgoing, _cursor, snapshot) = NetChannels::new();
        let signal = net.initial_snapshot_signal();

        net.set_initial_snapshot(0, &engine);
        assert_eq!(net.initial_snapshot_encode_count(), 1);

        for frame in 1..=10 {
            net.mark_initial_snapshot_dirty(frame, &engine);
        }
        assert_eq!(
            net.initial_snapshot_encode_count(),
            1,
            "advancing ticks without a reader must not encode"
        );
        assert_eq!(signal.dirty_frame(), Some(10));
        {
            let slot = snapshot.lock().expect("initial snapshot lock");
            let (frame, bytes) = slot.as_ref().expect("startup snapshot retained");
            assert_eq!(*frame, 0, "slot still holds the last encoded pair");
            assert!(!bytes.is_empty());
        }

        let generation = signal.request_encode();
        net.mark_initial_snapshot_dirty(11, &engine);
        assert_eq!(
            net.initial_snapshot_encode_count(),
            2,
            "the requesting mark encodes exactly once"
        );
        assert!(signal.snapshot_ready(generation, Some(11)));
        {
            let slot = snapshot.lock().expect("initial snapshot lock");
            let (frame, bytes) = slot.as_ref().expect("encoded snapshot");
            assert_eq!(*frame, 11);
            let decoded = Engine::decode_native_snapshot(bytes).expect("slot bytes decode");
            assert_eq!(
                decoded.encode_native_snapshot().as_slice(),
                bytes.as_slice()
            );
        }

        // A fresh request at the already-encoded frame reuses the pair.
        let generation = signal.request_encode();
        net.mark_initial_snapshot_dirty(11, &engine);
        assert_eq!(net.initial_snapshot_encode_count(), 2);
        assert!(signal.snapshot_ready(generation, Some(11)));
    }

    /// Tier-2 production divergence repro (3p/4p/5p frame-0 snapshots):
    /// the lazy signal used to key slot currency on the frame number
    /// alone, so a same-frame engine mutation after the bootstrap encode
    /// was invisible — `snapshot_ready` fast-path served the bootstrap
    /// pair and the servicing mark re-used it (`already_current`) for any
    /// joiner, while other joiners could receive a re-encoded pair under
    /// the same stamp. The game loop now declares boundary mutations via
    /// `invalidate_initial_snapshot`; the next servicing mark re-encodes
    /// exactly once and readers stop fast-path serving in between.
    #[test]
    fn same_frame_mutation_must_not_serve_stale_snapshot_repro() {
        let (engine, assets) = crate::test_support::fresh_engine();
        let (net, _incoming, _outgoing, _cursor, snapshot) = NetChannels::new();
        let signal = net.initial_snapshot_signal();

        // Bootstrap publish at frame 0 (canonical boundary bytes).
        net.set_initial_snapshot(0, &engine);
        assert_eq!(net.initial_snapshot_encode_count(), 1);
        let bootstrap_bytes = snapshot
            .lock()
            .expect("initial snapshot lock")
            .clone()
            .expect("bootstrap snapshot")
            .1;

        // Engine mutates while still stamped at frame 0; the game loop
        // declares the boundary mutation at the mutation site.
        let mut mutated = engine.clone();
        mutated
            .advance_frame(&assets, crate::engine::SimulationFrameInput::default())
            .expect("advance mutated engine");
        let mutated_bytes = mutated.encode_native_snapshot();
        assert_ne!(
            bootstrap_bytes, mutated_bytes,
            "repro requires the mutated encode to differ from bootstrap"
        );
        net.invalidate_initial_snapshot();

        let generation = signal.request_encode();
        assert!(
            !signal.snapshot_ready(generation, Some(0)),
            "stale same-frame pair must not fast-path serve after invalidation"
        );

        net.mark_initial_snapshot_dirty(0, &mutated);
        assert_eq!(
            net.initial_snapshot_encode_count(),
            2,
            "the servicing same-frame mark re-encodes exactly once"
        );
        let served = snapshot
            .lock()
            .expect("initial snapshot lock")
            .clone()
            .expect("served snapshot");
        assert_eq!(served.0, 0);
        assert_eq!(
            served.1, mutated_bytes,
            "served bytes must decode to the current engine state at the stamped frame"
        );
        assert!(signal.snapshot_ready(generation, Some(served.0)));

        // No new mutation declared: a fresh request at the same frame
        // reuses the pair without another encode (lazy path preserved).
        let generation = signal.request_encode();
        net.mark_initial_snapshot_dirty(0, &mutated);
        assert_eq!(net.initial_snapshot_encode_count(), 2);
        assert!(signal.snapshot_ready(generation, Some(0)));
    }

    /// The graphical PostInitialize tail runs at an already-snapshotted
    /// frame (frame 0 paused at the begin barrier). Its refresh must not
    /// replace the canonical bootstrap bytes under the same stamp — every
    /// adopter re-executes the stage from those bytes. The guarded setter
    /// encodes only when the slot is not already at the frame.
    #[test]
    fn stage_refresh_does_not_replace_canonical_same_frame_snapshot() {
        let (engine, assets) = crate::test_support::fresh_engine();
        let (net, _incoming, _outgoing, _cursor, snapshot) = NetChannels::new();

        net.set_initial_snapshot(0, &engine);
        assert_eq!(net.initial_snapshot_encode_count(), 1);
        let canonical_bytes = snapshot
            .lock()
            .expect("initial snapshot lock")
            .clone()
            .expect("canonical snapshot")
            .1;

        let mut mutated = engine.clone();
        mutated
            .advance_frame(&assets, crate::engine::SimulationFrameInput::default())
            .expect("advance mutated engine");

        assert!(
            !net.set_initial_snapshot_if_frame_changed(0, &mutated),
            "same-frame stage refresh must not re-encode over canonical bytes"
        );
        assert_eq!(net.initial_snapshot_encode_count(), 1);
        {
            let slot = snapshot.lock().expect("initial snapshot lock");
            let (frame, bytes) = slot.as_ref().expect("canonical snapshot retained");
            assert_eq!(*frame, 0);
            assert_eq!(bytes.as_slice(), canonical_bytes.as_slice());
        }

        // A changed frame (the stage landed after the timeline advanced)
        // still re-anchors eagerly.
        assert!(net.set_initial_snapshot_if_frame_changed(1, &mutated));
        assert_eq!(net.initial_snapshot_encode_count(), 2);
        let slot = snapshot.lock().expect("initial snapshot lock");
        let (frame, bytes) = slot.as_ref().expect("re-anchored snapshot");
        assert_eq!(*frame, 1);
        assert_eq!(
            bytes.as_slice(),
            mutated.encode_native_snapshot().as_slice()
        );
    }

    #[test]
    fn publish_initial_snapshot_encodes_once_and_reuses_bytes() {
        let (engine, assets) = crate::test_support::fresh_engine();
        let (net, _incoming, outgoing, _cursor, snapshot) = NetChannels::new();
        let sealed = net.seal_level_assets(&assets);

        net.publish_initial_snapshot(7, &engine)
            .expect("publish initial snapshot");
        assert_eq!(
            net.initial_snapshot_encode_count(),
            1,
            "publish must encode once, not once for the slot and once for the wire"
        );
        let sent_bytes = match outgoing.try_recv().expect("outbound snapshot") {
            NetOutbound::InitialSnapshot {
                frame,
                engine_bytes,
                assets_digest,
            } => {
                assert_eq!(frame, 7);
                assert_eq!(
                    assets_digest, sealed,
                    "outbound snapshot carries the sealed assets digest"
                );
                engine_bytes
            }
            other => panic!("unexpected outbound message: {other:?}"),
        };
        let slot = snapshot.lock().expect("initial snapshot lock");
        let (frame, slot_bytes) = slot.as_ref().expect("published snapshot");
        assert_eq!(*frame, 7);
        assert_eq!(
            slot_bytes.as_slice(),
            sent_bytes.as_slice(),
            "slot and outbound message are byte-identical reuse of one encode"
        );
    }

    #[test]
    fn publish_initial_snapshot_before_seal_fails_without_encoding() {
        let (engine, _assets) = crate::test_support::fresh_engine();
        let (net, _incoming, outgoing, _cursor, _snapshot) = NetChannels::new();

        let error = net
            .publish_initial_snapshot(0, &engine)
            .expect_err("unsealed publish must fail loudly");
        assert!(
            error.contains("before level assets were sealed"),
            "unexpected refusal: {error}"
        );
        assert_eq!(net.initial_snapshot_encode_count(), 0);
        assert!(
            outgoing.try_recv().is_err(),
            "no outbound snapshot may escape unsealed"
        );
    }

    #[test]
    fn digest_published_once_per_mission() {
        let (engine, assets) = crate::test_support::fresh_engine();
        let (net, _incoming, _outgoing, _cursor, _snapshot) = NetChannels::new();

        let sealed = net.seal_level_assets(&assets);
        assert_eq!(sealed, assets.assets_digest(None));
        assert_eq!(net.sealed_assets_digest(), Some(sealed));
        assert_eq!(net.assets_digest_compute_count(), 1);

        // Re-sealing (even from different assets) returns the sealed value
        // without recomputing: the digest is mission-constant.
        let (_other_engine, other_assets) = crate::test_support::fresh_engine();
        let mut diverged = other_assets;
        diverged.scripts.mission_name = Some("other_mission".into());
        assert_eq!(net.seal_level_assets(&diverged), sealed);
        assert_eq!(net.assets_digest_compute_count(), 1);

        // Per-tick snapshot publishes never recompute the digest.
        for frame in 1..=10 {
            net.set_initial_snapshot(frame, &engine);
            net.mark_initial_snapshot_dirty(frame, &engine);
        }
        assert_eq!(net.sealed_assets_digest(), Some(sealed));
        assert_eq!(
            net.assets_digest_compute_count(),
            1,
            "per-tick publishes must not recompute the sealed digest"
        );
    }

    #[test]
    fn initial_snapshot_roundtrips_assets_digest_through_bitcode() {
        let digest = [0x5a; 32];
        let msg = NetMsg::InitialSnapshot {
            frame: 41,
            engine_bytes: vec![3, 7],
            assets_digest: digest,
        };
        let decoded = decode_msg(&encode_msg(&msg)).expect("decode initial snapshot");
        assert!(matches!(
            decoded,
            NetMsg::InitialSnapshot {
                frame: 41,
                engine_bytes,
                assets_digest,
            } if engine_bytes == [3, 7] && assets_digest == digest
        ));
    }

    #[test]
    fn snapshot_reader_during_dirty_marks_gets_consistent_pairs() {
        let (engine, _assets) = crate::test_support::fresh_engine();
        let (net, _incoming, _outgoing, _cursor, snapshot) = NetChannels::new();
        net.set_initial_snapshot(0, &engine);

        let signal = net.initial_snapshot_signal();
        let reader_snapshot = Arc::clone(&snapshot);
        let reader_signal = Arc::clone(&signal);
        let reader_done = Arc::new(AtomicBool::new(false));
        let reader_finished = Arc::clone(&reader_done);
        // Engine encode/decode is deep enough to need the large-stack
        // thread the rollback-snapshot tests use.
        let reader = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let mut frames = Vec::new();
                for _ in 0..10 {
                    let generation = reader_signal.request_encode();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    loop {
                        let encoded_frame = reader_snapshot
                            .lock()
                            .expect("initial snapshot lock")
                            .as_ref()
                            .map(|(frame, _)| *frame);
                        if reader_signal.snapshot_ready(generation, encoded_frame) {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "handshake request was never satisfied by the game loop"
                        );
                        std::thread::yield_now();
                    }
                    let slot = reader_snapshot
                        .lock()
                        .expect("initial snapshot lock")
                        .clone()
                        .expect("satisfied request retains an encoded pair");
                    Engine::decode_native_snapshot(&slot.1)
                        .expect("reader pair decodes as one engine state");
                    frames.push(slot.0);
                }
                reader_finished.store(true, Ordering::Release);
                frames
            })
            .expect("spawn snapshot reader thread");

        // The writer races ahead of the reader (dirty marks are one atomic
        // store; the reader spends its time decoding), so bound the loop by
        // time, not frames: every reader request is satisfied by the next
        // mark, and a genuinely stuck reader fails here instead of hanging.
        let writer_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut frame = 0;
        while !reader_done.load(Ordering::Acquire) {
            frame += 1;
            net.mark_initial_snapshot_dirty(frame, &engine);
            assert!(
                std::time::Instant::now() < writer_deadline,
                "reader did not finish after {frame} writer frames"
            );
            std::thread::yield_now();
        }
        let frames = reader.join().expect("reader thread panicked");
        assert_eq!(frames.len(), 10);
        assert!(
            frames.windows(2).all(|pair| pair[0] <= pair[1]),
            "reader observed non-monotonic snapshot frames: {frames:?}"
        );
        assert!(
            net.initial_snapshot_encode_count() >= 2,
            "reader requests caused real encodes beyond startup"
        );
    }

    /// Measurement print for the lazy-publish change: one real encode's byte
    /// length and wall time on the test engine. The pre-change code paid
    /// this on every advancing tick (plus twice per publish); the counter
    /// assertions above pin the post-change counts. Run with `--nocapture`
    /// to read the numbers; the assertions only require a decodable encode.
    #[test]
    fn initial_snapshot_encode_cost_measurement() {
        let (engine, _assets) = crate::test_support::fresh_engine();
        let started = std::time::Instant::now();
        let bytes = engine.encode_native_snapshot();
        let elapsed_us = started.elapsed().as_micros();
        println!(
            "initial snapshot encode: {} bytes in {} us (test engine)",
            bytes.len(),
            elapsed_us
        );
        assert!(!bytes.is_empty());
        assert!(Engine::decode_native_snapshot(&bytes).is_ok());
    }
}
