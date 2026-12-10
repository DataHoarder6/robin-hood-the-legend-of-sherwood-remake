//! Replay admission limits shared by the canonical codec, the verifier job and
//! the operator worker configuration.
//!
//! The type lives in this leaf crate so the codec, the leaderboard protocol and
//! the deterministic engine can all name it without a dependency cycle. Its
//! field names and order are the job and `worker.toml` wire contract.

use crate::ValidationError;

/// Fixed build identity field of a compact replay header.
pub const VERSION_HASH_BYTES: usize = 12;

/// Independent ceilings for every untrusted expansion and typed work stage.
///
/// The defaults are intentionally much larger than the measured local corpus
/// (15 recordings; largest JSONL 1.314 MB, 3,746 frames, ~1 KB campaign), while
/// remaining small enough for the verifier worker's external resource limits
/// to terminate amplification safely. See `crates/robin_highscores/README.md`.
///
/// Wire contract: all 22 fields are required and no unknown fields are
/// accepted. This is an intentional break from fork/main, where this type
/// carried `#[serde(default)]` in `robin_replay_format` and partial or empty
/// limits JSON/TOML decoded with the remaining fields defaulted. During the
/// move to this leaf crate the default was dropped so a partial document
/// fails closed with a missing-field error instead of silently admitting
/// ceilings the operator did not write. Stray keys inside `[limits]` are
/// likewise rejected, matching the outer `deny_unknown_fields` on
/// `VerifierJobV2` and `WorkerConfig` and the deleted `VerificationLimitsV1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayAdmissionLimits {
    /// Entire binary artifact.
    pub max_input_bytes: usize,
    /// Zstd frame bytes after the fixed header.
    pub max_compressed_bytes: usize,
    /// Bitcode bytes emitted by zstd.
    pub max_decompressed_bytes: usize,
    /// Maximum zstd frame window accepted by the decoder.
    pub max_zstd_window_log: u32,
    /// Fixed build identity field; the verifier policy signs this ceiling
    /// independently even though the canonical grammar requires 12 bytes.
    pub max_version_hash_bytes: usize,
    pub max_mission_id_bytes: usize,
    /// Opaque bitcode campaign snapshot in the replay header.
    pub max_campaign_bytes: usize,
    pub max_frames: usize,
    /// Direct fact/action/command/control entries in one frame.
    pub max_entries_per_frame: usize,
    /// Direct entries over the complete replay.
    pub max_total_frame_entries: usize,
    /// Entries in any typed nested sequence or map below a frame/config.
    pub max_typed_collection_entries: usize,
    /// UTF-8 bytes in any typed string below a frame/config.
    pub max_typed_string_bytes: usize,
    /// Combined typed string bytes below all frames/config.
    pub max_total_typed_string_bytes: usize,
    /// Serializer nodes plus collection elements below all frames/config.
    pub max_total_typed_work: usize,
    /// Mission records across the decoded campaign and every retained snapshot.
    pub max_campaign_missions: usize,
    /// Character descriptions across the campaign and retained snapshots.
    pub max_campaign_characters: usize,
    /// Aggregate entries in campaign identity/index/name collections,
    /// including recruited-character records retained in attempt history.
    pub max_campaign_collection_entries: usize,
    /// Production points across every sector and retained campaign layer.
    pub max_campaign_production_points: usize,
    /// Production occupants across every sector and retained campaign layer.
    pub max_campaign_production_occupants: usize,
    /// Immutable mission-attempt records across every retained campaign layer.
    pub max_campaign_history_attempts: usize,
    /// UTF-8 bytes in one campaign-owned character or peasant name.
    pub max_campaign_string_bytes: usize,
    /// Maximum nesting depth for pre-mission or practice-return snapshots.
    /// The current schema is nonrecursive, so public admission permits one.
    pub max_campaign_snapshot_depth: usize,
}

pub const DEFAULT_REPLAY_ADMISSION_LIMITS: ReplayAdmissionLimits = ReplayAdmissionLimits {
    max_input_bytes: 16 * 1024 * 1024 + 64,
    max_compressed_bytes: 12 * 1024 * 1024,
    max_decompressed_bytes: 16 * 1024 * 1024,
    // The decoded artifact itself is capped at 16 MiB, so a canonical stream
    // never needs a history window larger than 2^24 bytes. Zstd level 19's
    // canonical encoder currently declares <=8 MiB for measured replays.
    max_zstd_window_log: 24,
    max_version_hash_bytes: VERSION_HASH_BYTES,
    max_mission_id_bytes: 256,
    max_campaign_bytes: 8 * 1024 * 1024,
    max_frames: 500_000,
    max_entries_per_frame: 4_096,
    max_total_frame_entries: 1_000_000,
    max_typed_collection_entries: 65_536,
    max_typed_string_bytes: 16 * 1024,
    max_total_typed_string_bytes: 4 * 1024 * 1024,
    max_total_typed_work: 16_000_000,
    max_campaign_missions: 4_096,
    max_campaign_characters: 16_384,
    max_campaign_collection_entries: 65_536,
    max_campaign_production_points: 65_536,
    max_campaign_production_occupants: 16_384,
    max_campaign_history_attempts: 1_000_000,
    max_campaign_string_bytes: 16 * 1024,
    max_campaign_snapshot_depth: 1,
};

/// Larger isolated-worker lane for local/browser playback of current-schema
/// custom missions. Ranked/server admission deliberately continues to use
/// [`DEFAULT_REPLAY_ADMISSION_LIMITS`]; accepting executable packages there is
/// a separate trust-policy decision, not a transport-size side effect.
pub const LOCAL_CUSTOM_REPLAY_ADMISSION_LIMITS: ReplayAdmissionLimits = ReplayAdmissionLimits {
    max_input_bytes: 64 * 1024 * 1024 + 64,
    max_compressed_bytes: 48 * 1024 * 1024,
    max_decompressed_bytes: 64 * 1024 * 1024,
    max_zstd_window_log: 26,
    max_version_hash_bytes: VERSION_HASH_BYTES,
    max_mission_id_bytes: 256,
    max_campaign_bytes: 8 * 1024 * 1024,
    max_frames: 500_000,
    max_entries_per_frame: 4_096,
    max_total_frame_entries: 1_000_000,
    max_typed_collection_entries: 18 * 1024 * 1024,
    max_typed_string_bytes: 16 * 1024,
    max_total_typed_string_bytes: 4 * 1024 * 1024,
    max_total_typed_work: 48_000_000,
    max_campaign_missions: 4_096,
    max_campaign_characters: 16_384,
    max_campaign_collection_entries: 65_536,
    max_campaign_production_points: 65_536,
    max_campaign_production_occupants: 16_384,
    max_campaign_history_attempts: 1_000_000,
    max_campaign_string_bytes: 16 * 1024,
    max_campaign_snapshot_depth: 1,
};

impl Default for ReplayAdmissionLimits {
    fn default() -> Self {
        DEFAULT_REPLAY_ADMISSION_LIMITS
    }
}

impl ReplayAdmissionLimits {
    /// Reject any field outside its accepted range or above `ceiling`.
    ///
    /// The compiled policy is the ceiling: an operator or job may tighten a
    /// limit, but a value above what this build admits is an error rather than
    /// a silent clamp.
    pub fn validate_within(&self, ceiling: &Self) -> Result<(), ValidationError> {
        for (field, value, minimum, maximum) in [
            (
                "limits.max_input_bytes",
                self.max_input_bytes,
                1,
                ceiling.max_input_bytes,
            ),
            (
                "limits.max_compressed_bytes",
                self.max_compressed_bytes,
                1,
                ceiling.max_compressed_bytes,
            ),
            (
                "limits.max_decompressed_bytes",
                self.max_decompressed_bytes,
                1,
                ceiling.max_decompressed_bytes,
            ),
            (
                "limits.max_zstd_window_log",
                self.max_zstd_window_log as usize,
                // Zstd cannot address a window below 1 KiB.
                10,
                ceiling.max_zstd_window_log as usize,
            ),
            (
                "limits.max_version_hash_bytes",
                self.max_version_hash_bytes,
                1,
                ceiling.max_version_hash_bytes,
            ),
            (
                "limits.max_mission_id_bytes",
                self.max_mission_id_bytes,
                1,
                ceiling.max_mission_id_bytes,
            ),
            (
                "limits.max_campaign_bytes",
                self.max_campaign_bytes,
                1,
                ceiling.max_campaign_bytes,
            ),
            ("limits.max_frames", self.max_frames, 1, ceiling.max_frames),
            (
                "limits.max_entries_per_frame",
                self.max_entries_per_frame,
                1,
                ceiling.max_entries_per_frame,
            ),
            (
                "limits.max_total_frame_entries",
                self.max_total_frame_entries,
                1,
                ceiling.max_total_frame_entries,
            ),
            (
                "limits.max_typed_collection_entries",
                self.max_typed_collection_entries,
                1,
                ceiling.max_typed_collection_entries,
            ),
            (
                "limits.max_typed_string_bytes",
                self.max_typed_string_bytes,
                1,
                ceiling.max_typed_string_bytes,
            ),
            (
                "limits.max_total_typed_string_bytes",
                self.max_total_typed_string_bytes,
                1,
                ceiling.max_total_typed_string_bytes,
            ),
            (
                "limits.max_total_typed_work",
                self.max_total_typed_work,
                1,
                ceiling.max_total_typed_work,
            ),
            (
                "limits.max_campaign_missions",
                self.max_campaign_missions,
                1,
                ceiling.max_campaign_missions,
            ),
            (
                "limits.max_campaign_characters",
                self.max_campaign_characters,
                1,
                ceiling.max_campaign_characters,
            ),
            (
                "limits.max_campaign_collection_entries",
                self.max_campaign_collection_entries,
                1,
                ceiling.max_campaign_collection_entries,
            ),
            (
                "limits.max_campaign_production_points",
                self.max_campaign_production_points,
                1,
                ceiling.max_campaign_production_points,
            ),
            (
                "limits.max_campaign_production_occupants",
                self.max_campaign_production_occupants,
                1,
                ceiling.max_campaign_production_occupants,
            ),
            (
                "limits.max_campaign_history_attempts",
                self.max_campaign_history_attempts,
                1,
                ceiling.max_campaign_history_attempts,
            ),
            (
                "limits.max_campaign_string_bytes",
                self.max_campaign_string_bytes,
                1,
                ceiling.max_campaign_string_bytes,
            ),
            (
                "limits.max_campaign_snapshot_depth",
                self.max_campaign_snapshot_depth,
                1,
                ceiling.max_campaign_snapshot_depth,
            ),
        ] {
            if !(minimum..=maximum).contains(&value) {
                return Err(ValidationError::OutOfRange {
                    field,
                    minimum,
                    maximum,
                });
            }
        }
        Ok(())
    }
}
