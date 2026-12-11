//! Full game save payload — captures a snapshot of Engine + Campaign state.
//!
//! Logical fields are serialized through serde JSON. The header contains an
//! `"RHSG"` magic string and an explicit format version; this is distinct from
//! the original game's binary RHSG container in `robin_engine::legacy_save`.
//! Readers validate that header before deserializing the version-specific
//! payload.
//!
//! ## What gets serialized
//!
//! - Camera, mission win/loss, frame counter, engine locks, speed
//! - Shield protection, cheat flags, script globals
//! - Entities (PCs, NPCs, animals, mobile elements, animations, FX)
//! - Quick-select groups, selected PCs, fighter/soldier indices
//! - AI global state, messenger queue, short briefings
//! - FastFindGrid, pathfinder state, minimap, ground marks, titbits
//! - Sequence manager, shadow polygon, sound state
//! - Mission stats
//! - Campaign state (missions, gang, values, ARES, reservists, etc.)
//!
//! Not serialized (transient or re-derivable):
//! - DebugFlags, InputState, WeatherState
//! - Rendering surface handles, DrawManager, FrameHolder, SpriteScriptor
//! - Console and immutable mission-script program/native attachments (restored
//!   from `LevelAssets` after load)
//! - FailedPathRequest list (just a 100-frame grace timer)
//! - script_*_count / script_location_positions (recomputed from level data)
//! - hiking_paths, profile_manager (Arc'd immutable data reloaded at level init)

use crate::host::Host;
#[cfg(test)]
use robin_engine::engine as engine_api;
use robin_engine::engine::{Engine, LevelAssets, SnapshotRestoreError};
use std::fs;
use std::path::{Path, PathBuf};
use web_time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserializer as _;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::game::GamePersistentState;
use crate::persistence_input::{
    PersistenceInputError, SAVE_DOCUMENT_BYTES, THUMBNAIL_PNG_BYTES, validate_sha256_text,
    verify_sha256,
};
use crate::sound::SoundManager;
use sha2::{Digest, Sha256};

/// Stable identity of the complete runtime payload captured by a save.
///
/// This intentionally excludes [`SaveHeader`] metadata such as timestamps and
/// display text. Two payloads compare equal only when their engine, sound, and
/// host-owned persistent game state serialize identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum ReplaySaveIdentity {
    Payload([u8; 32]),
    /// Authority for one immutable checkpoint owned by this process only.
    SessionRestart(u64),
}

/// Complete in-mission state needed to reproduce the effect of loading a save.
///
/// Replay playback keeps these snapshots in memory at save-marker boundaries.
/// Restoring only `Engine` is insufficient: normal save loading also restores
/// sound and persistent `Game` flags and runs engine/host post-load fixups.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct GameRuntimeSnapshot {
    engine: robin_engine::engine::PersistedEngineState,
    sound: crate::sound::PersistedSoundManager,
    game_persistent: GamePersistentState,
}

impl GameRuntimeSnapshot {
    pub(crate) fn identity_of_live(
        engine: &Engine,
        host: &Host,
        game: &crate::game::Game,
    ) -> Result<ReplaySaveIdentity> {
        let mut game_persistent = game.persistent.clone();
        game_persistent.draw_hidden = host.frontend.input.feedback.draw_hidden;
        replay_save_identity(engine, &host.audio.sound, &game_persistent)
    }

    #[cfg(test)]
    pub(crate) fn replay_identity(&self) -> Result<ReplaySaveIdentity> {
        replay_identity_digest(&(&self.engine, &self.sound, &self.game_persistent))
    }

    /// Pin what a persisted save will restore, rather than a rollback clone.
    ///
    /// Typed owner projections select persisted state and reconstruct runtime
    /// state explicitly. No codec, map sorting, or clone/reset pass defines
    /// what survives the boundary; raw engine rollback cloning stays distinct.
    pub(crate) fn capture(engine: &Engine, host: &Host, game: &crate::game::Game) -> Result<Self> {
        let mut game_persistent = game.persistent.clone();
        game_persistent.draw_hidden = host.frontend.input.feedback.draw_hidden;
        let sound = crate::sound::PersistedSoundManager::capture(&host.audio.sound);
        let snapshot = Self {
            engine: engine
                .capture_persisted_state()
                .map_err(anyhow::Error::msg)
                .context("capturing persisted replay mission state")?,
            sound,
            game_persistent,
        };
        robin_util::persistence_validation::validate(&snapshot)
            .context("validating persisted mission envelope")?;
        Ok(snapshot)
    }

    pub(crate) fn apply_to_with_game(
        self,
        engine: &mut Engine,
        host: &mut Host,
        game: &mut crate::game::Game,
        assets: &LevelAssets,
    ) -> std::result::Result<(), SnapshotRestoreError> {
        apply_restored_mission(
            Engine::from_persisted_state(self.engine),
            self.sound.into_runtime(),
            self.game_persistent,
            engine,
            host,
            game,
            assets,
        )
    }
}

/// Replay markers are cold save-load checkpoints. Keep their engine compressed
/// while preserving the existing sound and host-state restoration boundary.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CompressedGameRuntimeSnapshot {
    engine: robin_engine::snapshot_storage::CompressedSnapshotBytes,
    sound: crate::sound::PersistedSoundManager,
    game_persistent: GamePersistentState,
}

/// Presentation state around an exact rollback checkpoint. Engine bytes have
/// their own compressed owner and are never projected through save loading.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ReplayPresentationSnapshot {
    sound: crate::sound::PersistedSoundManager,
    game_persistent: GamePersistentState,
}

impl ReplayPresentationSnapshot {
    pub(crate) fn capture(host: &Host, game: &crate::game::Game) -> Self {
        let mut game_persistent = game.persistent.clone();
        game_persistent.draw_hidden = host.frontend.input.feedback.draw_hidden;
        Self {
            sound: crate::sound::PersistedSoundManager::capture(&host.audio.sound),
            game_persistent,
        }
    }

    pub(crate) fn set_draw_hidden(&mut self, value: bool) {
        self.game_persistent.draw_hidden = value;
    }

    pub(crate) fn restore(&self, engine: &Engine, host: &mut Host, game: &mut crate::game::Game) {
        host.audio.sound = self.sound.clone().into_runtime();
        host.audio.sound.after_load(&engine.sound_sim().sources);
        host.post_load_reset();
        game.persistent = self.game_persistent.clone();
        host.frontend.input.feedback.draw_hidden = self.game_persistent.draw_hidden;
        game.apply_post_load_sync(false);
        game.post_load_resolution_resync();
    }

    pub(crate) fn saved_engine(&self, engine: &Engine) -> Result<CompressedGameRuntimeSnapshot> {
        Ok(CompressedGameRuntimeSnapshot {
            engine: robin_engine::snapshot_storage::CompressedSnapshotBytes::encode(
                &engine
                    .capture_persisted_state()
                    .map_err(anyhow::Error::msg)?,
            )
            .map_err(anyhow::Error::msg)?,
            sound: self.sound.clone(),
            game_persistent: self.game_persistent.clone(),
        })
    }
}

impl CompressedGameRuntimeSnapshot {
    pub(crate) fn capture(engine: &Engine, host: &Host, game: &crate::game::Game) -> Result<Self> {
        let snapshot = GameRuntimeSnapshot::capture(engine, host, game)?;
        Ok(Self {
            engine: robin_engine::snapshot_storage::CompressedSnapshotBytes::encode(
                &snapshot.engine,
            )
            .map_err(anyhow::Error::msg)?,
            sound: snapshot.sound,
            game_persistent: snapshot.game_persistent,
        })
    }

    pub(crate) fn apply_to_with_game(
        &self,
        engine: &mut Engine,
        host: &mut Host,
        game: &mut crate::game::Game,
        assets: &LevelAssets,
    ) -> Result<()> {
        let snapshot = GameRuntimeSnapshot {
            engine: self.engine.decode().map_err(anyhow::Error::msg)?,
            sound: self.sound.clone(),
            game_persistent: self.game_persistent.clone(),
        };
        snapshot
            .apply_to_with_game(engine, host, game, assets)
            .map_err(Into::into)
    }
}

/// One post-load path for a decoded disk payload and a pinned typed snapshot.
fn apply_restored_mission(
    restored_engine: Engine,
    restored_sound: SoundManager,
    game_persistent: GamePersistentState,
    engine: &mut Engine,
    host: &mut Host,
    game: &mut crate::game::Game,
    assets: &LevelAssets,
) -> std::result::Result<(), SnapshotRestoreError> {
    let draw_hidden = game_persistent.draw_hidden;
    *engine = Engine::restore_from_snapshot(
        &mut host.frontend.presentation.engine_display,
        restored_engine,
        assets,
    )?;
    host.audio.sound = restored_sound;
    host.audio.sound.after_load(&engine.sound_sim().sources);
    host.post_load_reset();
    game.persistent = game_persistent;
    host.frontend.input.feedback.draw_hidden = draw_hidden;
    Ok(())
}

fn replay_save_identity(
    engine: &Engine,
    sound: &SoundManager,
    game_persistent: &GamePersistentState,
) -> Result<ReplaySaveIdentity> {
    replay_identity_digest(&(engine, sound, game_persistent))
}

fn replay_identity_digest<T: Serialize + ?Sized>(value: &T) -> Result<ReplaySaveIdentity> {
    // Engine state contains maps keyed by domain types. Reuse the same
    // JSON-compatible serde conversion as the engine-dump endpoints so those
    // keys receive their stable string representation before JSON encoding.
    let value = robin_engine::json_value::to_json_value(value)
        .context("converting replay save identity to string-keyed JSON")?;
    let bytes = serde_json::to_vec(&value).context("serializing replay save identity")?;
    Ok(ReplaySaveIdentity::Payload(Sha256::digest(bytes).into()))
}

/// Atomically replace one persisted save/index file from a same-directory
/// temporary file. Keeping the temporary beside the destination ensures the
/// final rename cannot cross filesystem boundaries.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with_policy(path, bytes, true)
}

/// Publish a new slot without replacing a target created since allocation.
pub(crate) fn atomic_write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with_policy(path, bytes, false)
}

/// Stream `input` to a new file without buffering it and without replacing
/// any target created since allocation.
pub(crate) fn atomic_write_reader_new(path: &Path, input: impl std::io::Read) -> Result<()> {
    atomic_write_with_policy(path, input, false)
}

/// Copy through the same durable staging boundary without buffering the source.
pub(crate) fn atomic_copy(source: &Path, destination: &Path) -> Result<()> {
    let input = fs::File::open(source)
        .with_context(|| format!("opening atomic-copy source {}", source.display()))?;
    atomic_write_with_policy(destination, input, true)
}

/// Copy an optional file, returning false only when opening the source reports
/// that it is absent. Read and publication failures remain errors.
pub(crate) fn atomic_copy_if_exists(source: &Path, destination: &Path) -> Result<bool> {
    let input = match fs::File::open(source) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("opening atomic-copy source {}", source.display()));
        }
    };
    atomic_write_with_policy(destination, input, true)?;
    Ok(true)
}

fn atomic_write_with_policy(path: &Path, input: impl std::io::Read, overwrite: bool) -> Result<()> {
    use crate::desktop_persistence::{PublicationMode, PublicationOptions, publish_reader};
    path.parent()
        .context("atomic write target has no parent directory")?;
    // The autosave directory sweeps its own interrupted staging files by this
    // prefix on restart (see `savegame::autosave_store::native`).
    let autosave_write = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "autosaves.json" || name.starts_with("Autosave_"));
    let staging_prefix = if autosave_write {
        ".robin-autosave-staging-"
    } else {
        ".robin-atomic-staging-"
    };
    publish_reader(
        path,
        PublicationOptions {
            mode: if overwrite {
                PublicationMode::Replace
            } else {
                PublicationMode::CreateNew
            },
            staging_prefix,
            ..PublicationOptions::default()
        },
        input,
        |_| Ok(()),
    )
    .with_context(|| format!("atomically publishing {}", path.display()))
}

// ─── Thumbnail ───────────────────────────────────────────────────────

/// Default thumbnail dimensions.  Downsampled to a small fixed size to
/// keep the sibling file tiny.
pub const THUMB_WIDTH: u16 = 480;
pub const THUMB_HEIGHT: u16 = 360;

/// A small RGB565 thumbnail of the last rendered frame.
///
/// Written to a sibling PNG file (`<name>_thumb.png`) next to the save payload by
/// [`SaveGameManager::thumb_path`] / [`Thumbnail::write_to`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Thumbnail {
    pub width: u16,
    pub height: u16,
    /// Row-major RGB565 pixels, length = `width × height`.
    pub pixels: Vec<u16>,
}

impl Thumbnail {
    /// Build a thumbnail from a raw RGB565 pixel buffer.
    pub fn from_pixels(width: u16, height: u16, pixels: Vec<u16>) -> Option<Self> {
        let thumbnail = Self {
            width,
            height,
            pixels,
        };
        thumbnail.validate_layout().ok()?;
        Some(thumbnail)
    }

    pub(crate) fn validate_layout(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            bail!(
                "thumbnail dimensions must be non-zero: {}x{}",
                self.width,
                self.height
            );
        }
        // Every thumbnail that reaches `write_to` or a blob decode has a
        // bounded pixel count, whether it came from a PNG header or serde.
        robin_assets::decode_budget::decode_budget(
            robin_assets::decode_budget::DecodeFormat::Rgb565,
            usize::from(self.width),
            usize::from(self.height),
        )
        .map_err(anyhow::Error::from)?;
        let expected = usize::from(self.width) * usize::from(self.height);
        if self.pixels.len() != expected {
            bail!(
                "thumbnail RGB565 length mismatch: expected {}, got {}",
                expected,
                self.pixels.len()
            );
        }
        Ok(())
    }

    /// Build a thumbnail by nearest-neighbour downsampling an RGBA8 frame.
    pub fn from_rgba_downscaled(
        src_width: u32,
        src_height: u32,
        rgba: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Self> {
        let expected = u64::from(src_width)
            .checked_mul(u64::from(src_height))
            .and_then(|pixels| pixels.checked_mul(4))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .context("thumbnail source dimensions exceed RGBA layout")?;
        if rgba.len() != expected {
            bail!(
                "thumbnail source RGBA length mismatch: expected {}, got {}",
                expected,
                rgba.len()
            );
        }
        if src_width == 0 || src_height == 0 || width == 0 || height == 0 {
            bail!(
                "thumbnail dimensions must be non-zero: source={}x{}, target={}x{}",
                src_width,
                src_height,
                width,
                height
            );
        }

        let target_w = width as usize;
        let target_h = height as usize;
        let src_w = src_width as usize;
        let src_h = src_height as usize;
        let mut pixels = Vec::with_capacity(target_w * target_h);
        for ty in 0..target_h {
            let sy = (ty as u64 * src_h as u64 / target_h as u64) as usize;
            for tx in 0..target_w {
                let sx = (tx as u64 * src_w as u64 / target_w as u64) as usize;
                let off = (sy * src_w + sx) * 4;
                pixels.push(robin_util::color::rgb565(
                    rgba[off],
                    rgba[off + 1],
                    rgba[off + 2],
                ));
            }
        }

        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Write the thumbnail to `path` as a normal 8-bit RGB PNG file.
    pub fn write_to(&self, path: &Path) -> Result<()> {
        self.validate_layout()
            .with_context(|| format!("validating thumbnail {}", path.display()))?;
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        {
            let mut writer = encoder
                .write_header()
                .with_context(|| format!("writing thumbnail PNG header {}", path.display()))?;
            writer
                .write_image_data(&self.rgb888_pixels())
                .with_context(|| format!("writing thumbnail PNG data {}", path.display()))?;
            writer
                .finish()
                .with_context(|| format!("finishing thumbnail PNG {}", path.display()))?;
        }
        if encoded.len() > THUMBNAIL_PNG_BYTES {
            return Err(PersistenceInputError::TooLarge {
                artifact: "thumbnail",
                limit: THUMBNAIL_PNG_BYTES,
                actual: encoded.len() as u64,
            }
            .into());
        }
        atomic_write(path, &encoded)
    }

    /// Read an optional thumbnail, distinguishing absence from unreadable or
    /// corrupt data. Callers may omit failed previews only after reporting the error.
    pub(crate) fn read_optional_from(path: &Path) -> Result<Option<Self>> {
        match Self::read_from(path) {
            Ok(thumbnail) => Ok(Some(thumbnail)),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Read a thumbnail written by [`write_to`](Self::write_to).
    pub fn read_from(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)
            .with_context(|| format!("reading thumbnail {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("reading thumbnail metadata {}", path.display()))?;
        if !metadata.is_file() {
            return Err(PersistenceInputError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("thumbnail is not a regular file: {}", path.display()),
            ))
            .into());
        }
        if metadata.len() > THUMBNAIL_PNG_BYTES as u64 {
            return Err(PersistenceInputError::TooLarge {
                artifact: "thumbnail",
                limit: THUMBNAIL_PNG_BYTES,
                actual: metadata.len(),
            }
            .into());
        }
        let decoder = png::Decoder::new_with_limits(
            std::io::BufReader::new(file),
            png::Limits {
                bytes: robin_assets::packed_sprite::SPRITE_PIXEL_LIMIT * 4 + 1024 * 1024,
            },
        );
        let mut reader = decoder
            .read_info()
            .with_context(|| format!("decoding thumbnail PNG header {}", path.display()))?;
        // Reject unsupported dimensions and formats before allocating or decoding
        // the image; thumbnails store u16 dimensions and eight-bit RGB channels.
        let header = reader.info();
        let width: u16 = header
            .width
            .try_into()
            .with_context(|| format!("thumbnail PNG width exceeds u16 for {}", path.display()))?;
        let height: u16 = header
            .height
            .try_into()
            .with_context(|| format!("thumbnail PNG height exceeds u16 for {}", path.display()))?;
        if header.bit_depth != png::BitDepth::Eight {
            bail!(
                "unsupported thumbnail PNG bit depth {:?} for {}",
                header.bit_depth,
                path.display()
            );
        }
        let format = match header.color_type {
            png::ColorType::Rgb => robin_assets::decode_budget::DecodeFormat::Rgb8,
            png::ColorType::Rgba => robin_assets::decode_budget::DecodeFormat::Rgba8,
            other => {
                bail!(
                    "unsupported thumbnail PNG color type {:?} for {}",
                    other,
                    path.display()
                );
            }
        };
        // The header's dimensions are attacker-chosen until the shared picture
        // budget admits them; this runs before any pixel buffer is sized.
        let budget = robin_assets::decode_budget::decode_budget(
            format,
            usize::from(width),
            usize::from(height),
        )
        .map_err(anyhow::Error::from)
        .with_context(|| format!("sizing thumbnail PNG {}", path.display()))?;
        let output_size = reader.output_buffer_size().ok_or_else(|| {
            anyhow::anyhow!("unknown thumbnail PNG output size for {}", path.display())
        })?;
        if output_size > budget.bytes() {
            bail!(
                "thumbnail PNG needs {output_size} bytes for {}; the {}-byte budget is smaller",
                path.display(),
                budget.bytes()
            );
        }
        let mut buf = vec![0; output_size];
        let info = reader
            .next_frame(&mut buf)
            .with_context(|| format!("decoding thumbnail PNG frame {}", path.display()))?;
        let data = &buf[..info.buffer_size()];
        let expected_pixels = usize::from(width) * usize::from(height);
        let channels = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            other => {
                bail!(
                    "unsupported thumbnail PNG color type {:?} for {}",
                    other,
                    path.display()
                );
            }
        };
        let chunks = data.chunks_exact(channels);
        if !chunks.remainder().is_empty() {
            bail!("incomplete thumbnail PNG pixel for {}", path.display());
        }
        if chunks.len() != expected_pixels {
            bail!(
                "thumbnail PNG pixel count mismatch for {}: expected {}, got {}",
                path.display(),
                expected_pixels,
                chunks.len()
            );
        }
        let pixels = chunks
            .map(|chunk| robin_util::color::rgb565(chunk[0], chunk[1], chunk[2]))
            .collect();
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    fn rgb888_pixels(&self) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(self.pixels.len() * 3);
        for &pixel in &self.pixels {
            let (r, g, b) = robin_util::color::rgb565_to_rgb8(pixel);
            rgb.extend_from_slice(&[r, g, b]);
        }
        rgb
    }
}

// ─── Header ──────────────────────────────────────────────────────────

/// Magic bytes at the start of every save file.
pub const SAVE_MAGIC: &str = "RHSG";

/// One on-disk save schema. Each variant has exactly one decode path: its own
/// arm in the migration chain (`migrate_to_current`).
///
/// A version is a schema identity, not a compatibility range. A document
/// labelled with a version is decoded as exactly that version's document and
/// then migrated forward. An additive field added under an already released
/// version keeps its `#[serde(default)]` until a version bump gives it a
/// migration arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SaveFormatVersion {
    /// Version 96 predates exact team selection (`CoopRules.team`).
    V96,
    /// The current schema.
    V97,
}

impl SaveFormatVersion {
    pub const MIN_SUPPORTED: Self = Self::V96;
    pub const CURRENT: Self = Self::V97;

    pub const fn number(self) -> u32 {
        match self {
            Self::V96 => 96,
            Self::V97 => 97,
        }
    }

    /// The one version parser: every acceptance and rejection text comes from
    /// here.
    pub fn from_u32(raw: u32) -> Result<Self> {
        let mut version = Self::MIN_SUPPORTED;
        loop {
            if version.number() == raw {
                return Ok(version);
            }
            match version.next() {
                Some((next, _)) => version = next,
                None => break,
            }
        }
        if raw > SAVE_FORMAT_VERSION {
            bail!(
                "unsupported save file version: expected {SAVE_FORMAT_VERSION}, got {raw} (save is newer than this build)"
            );
        }
        bail!("unsupported save file version: expected {SAVE_FORMAT_VERSION}, got {raw}")
    }

    pub fn is_supported(raw: u32) -> bool {
        Self::from_u32(raw).is_ok()
    }

    /// The next version and the migration that produces it.
    ///
    /// A version step and its migration are one value, so a new variant cannot
    /// be added without a migration: `migrate_to_current` has no placeholder
    /// arm to leave behind.
    fn next(self) -> Option<(Self, SaveMigration)> {
        match self {
            Self::V96 => Some((Self::V97, migrate_96_to_97)),
            Self::V97 => None,
        }
    }
}

/// Current on-disk save schema version.
///
/// Disk saves are JSON; binary network and replay codecs have separate
/// versions. Bump this only with a new [`SaveFormatVersion`] variant and its
/// migration arm.
pub const SAVE_FORMAT_VERSION: u32 = SaveFormatVersion::CURRENT.number();

/// Whether `version` is one of the schemas this build can decode.
pub fn is_supported_save_version(version: u32) -> bool {
    SaveFormatVersion::is_supported(version)
}

/// Human-facing provenance captured when a save is written.
///
/// Mission and player names are snapshots, rather than live lookups. This
/// keeps an exported save self-describing if the active profile is renamed or
/// the game is later started with a different localization or mod set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveProvenance {
    pub mission_name: String,
    pub player_profile_id: u32,
    pub player_name: String,
}

impl SaveProvenance {
    pub fn new(mission_name: String, player_profile_id: u32, player_name: String) -> Result<Self> {
        let provenance = Self {
            mission_name,
            player_profile_id,
            player_name,
        };
        provenance.validate()?;
        Ok(provenance)
    }

    fn validate(&self) -> Result<()> {
        if self.mission_name.trim().is_empty() {
            bail!("save provenance requires a non-empty mission name");
        }
        if self.player_name.trim().is_empty() {
            bail!("save provenance requires a non-empty player name");
        }
        Ok(())
    }
}

/// Save file header.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveHeader {
    /// Magic identifier — always `"RHSG"`.
    pub magic: String,
    /// Save format version.
    pub version: u32,
    /// Mission ID this save belongs to.  Used to refuse loading a save
    /// for a different level.
    pub mission_id: u32,
    /// Exact immutable mission assets required before engine construction.
    pub mission_assets: robin_engine::mission_assets::MissionAssetDescriptor,
    /// Exact mission catalog, including profiles allocated during this session.
    /// Older saves omit it and can only restore profiles identified by their descriptor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_profiles: Option<Vec<robin_engine::profiles::MissionProfile>>,
    /// Unix epoch seconds at save time.
    pub timestamp_unix: u64,
    /// Human-readable label chosen by the player (empty for auto saves).
    pub display_text: String,
    /// Local state capture made during multiplayer for diagnostics only.
    /// Not a direct live-session transition source. A fresh campaign lobby can
    /// adopt the world after validation and rebinding its seats.
    pub multiplayer_diagnostic: bool,
    #[serde(default)]
    pub cooperative_campaign: Option<robin_engine::coop::CoopRules>,
    /// Mission and player identity frozen at save time. This is mandatory for
    /// every native Rust save; original-game saves use a separate importer.
    pub provenance: SaveProvenance,
    /// Durable marker in the complete chronological mission recording.
    pub replay: Option<crate::replay_archive::SaveReplayLink>,
}

impl SaveHeader {
    pub fn new(
        mission_id: u32,
        mission_assets: robin_engine::mission_assets::MissionAssetDescriptor,
        display_text: String,
        provenance: SaveProvenance,
    ) -> Result<Self> {
        let timestamp_unix = unix_timestamp_now()?;
        provenance.validate()?;
        mission_assets.validate().map_err(anyhow::Error::msg)?;
        Ok(Self {
            magic: SAVE_MAGIC.to_string(),
            version: SAVE_FORMAT_VERSION,
            mission_id,
            mission_assets,
            mission_profiles: None,
            timestamp_unix,
            display_text,
            multiplayer_diagnostic: false,
            cooperative_campaign: None,
            provenance,
            replay: None,
        })
    }

    /// Restore only an exact catalog extension. Validate the whole extension
    /// before mutation so incompatible or malformed saves leave profiles intact.
    pub(crate) fn restore_mission_profiles(
        &self,
        profiles: &mut robin_engine::profiles::ProfileManager,
    ) -> Result<()> {
        let Some(saved) = &self.mission_profiles else {
            return Ok(());
        };
        profiles
            .restore_mission_catalog(saved)
            .map_err(anyhow::Error::msg)
    }

    /// Validate the header's own structure: magic, mission identity, immutable
    /// assets and provenance. Payload version compatibility is deliberately
    /// not checked here so an index rebuild can still list a save written by
    /// another build; selecting that slot reports the version error.
    pub fn validate_structure(&self) -> Result<()> {
        if self.magic != SAVE_MAGIC {
            bail!(
                "invalid save file magic: expected {SAVE_MAGIC:?}, got {:?}",
                self.magic
            );
        }
        // Payload version compatibility is deliberately not checked here:
        // an index rebuild must still list saves written by another build.
        if self.mission_id == 0 {
            bail!("invalid save mission ID: zero is not a valid mission");
        }
        self.mission_assets.validate().map_err(anyhow::Error::msg)?;
        self.provenance.validate()?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_structure()?;
        SaveFormatVersion::from_u32(self.version)?;
        Ok(())
    }

    /// Read only the header object of a save payload.
    ///
    /// The save index is a cache: a rebuild needs the header's identity
    /// fields, not the simulation body. The read is bounded by
    /// [`SAVE_DOCUMENT_BYTES`] before any parsing allocates from it, and
    /// [`probe_header`] drains the body with `IgnoredAny` — structurally
    /// parsed, never materialized — so only the header span is decoded.
    ///
    /// serde_json offers no early-exit map read: both `deserialize_map`
    /// and `deserialize_any` call `end_map()` after `visit_map` returns,
    /// discarding a successfully decoded entry as `TrailingComma` when
    /// the cursor still sits on `,`. The header therefore cannot be
    /// streamed out from under a following body through the `Deserializer`
    /// machinery. The drain parses the object's structure (an invalid
    /// entry before the closing brace is an error, exactly as a full load
    /// would fail), but content after the closing brace is never examined
    /// — the same tolerance [`probe_header`] already pins.
    ///
    /// Both accepted document shapes are read: a bare payload, and the sealed
    /// storage envelope around one (its version and checksum are verified
    /// before the header is adopted, exactly as a full load verifies them).
    pub fn read_from_payload(path: &Path) -> Result<Self> {
        let json = crate::persistence_input::read_utf8(path, SAVE_DOCUMENT_BYTES, "save file")
            .with_context(|| format!("reading save payload {}", path.display()))?;
        let payload = match probe_save_document(&json)
            .with_context(|| format!("parsing save payload {}", path.display()))?
        {
            SaveDocumentShape::Bare => &json,
            SaveDocumentShape::Envelope => {
                let envelope: SaveEnvelope<'_> =
                    serde_json::from_str(&json).context("parsing save envelope")?;
                if envelope.version != SAVE_ENVELOPE_VERSION {
                    return Err(PersistenceInputError::UnsupportedEnvelopeVersion {
                        artifact: "save file",
                        version: envelope.version,
                        expected: SAVE_ENVELOPE_VERSION,
                    }
                    .into());
                }
                validate_sha256_text("save file", &envelope.sha256)?;
                verify_sha256(
                    "save file",
                    &envelope.sha256,
                    envelope.payload.get().as_bytes(),
                )?;
                envelope.payload.get()
            }
        };
        let header_span = probe_header(payload)
            .with_context(|| format!("parsing save payload {}", path.display()))?;
        let header: Self = serde_json::from_str(header_span.get())
            .with_context(|| format!("parsing save payload {}", path.display()))?;
        header.validate_structure()?;
        Ok(header)
    }
}

/// Current wall-clock time as Unix seconds on native and browser builds.
///
/// A broken/pre-epoch clock is an error. Callers must not substitute epoch
/// zero because it would turn corrupted metadata into a plausible date.
pub fn unix_timestamp_now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")
        .map(|duration| duration.as_secs())
}

/// Preflighted payload whose optional identity belongs to this exact immutable
/// checkpoint. Unwrapping for mutation or transport deliberately drops that
/// process-local authority; serialized saves can never acquire it.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PreparedGameSave {
    payload: GameSaveFile,
    #[serde(skip)]
    session_identity: Option<ReplaySaveIdentity>,
}

impl std::fmt::Debug for PreparedGameSave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedGameSave")
            .field("header", &self.payload.header)
            .field("session_identity", &self.session_identity)
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for PreparedGameSave {
    type Target = GameSaveFile;
    fn deref(&self) -> &Self::Target {
        &self.payload
    }
}

impl From<GameSaveFile> for PreparedGameSave {
    fn from(payload: GameSaveFile) -> Self {
        Self {
            payload,
            session_identity: None,
        }
    }
}

impl PreparedGameSave {
    pub(crate) fn session_identity(&self) -> Option<ReplaySaveIdentity> {
        self.session_identity
    }

    pub(crate) fn replay_identity(&self) -> Result<ReplaySaveIdentity> {
        match self.session_identity {
            Some(identity) => Ok(identity),
            None => self.payload.replay_identity(),
        }
    }

    pub(crate) fn apply_to_with_game(
        self,
        engine: &mut Engine,
        host: &mut Host,
        game: &mut crate::game::Game,
        assets: &LevelAssets,
    ) -> std::result::Result<(), SnapshotRestoreError> {
        self.payload.apply_to_with_game(engine, host, game, assets)
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn capture_session_restart(
        engine: &Engine,
        host: &Host,
        game: &crate::game::Game,
        header: SaveHeader,
    ) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_CHECKPOINT: AtomicU64 = AtomicU64::new(1);
        let snapshot = GameRuntimeSnapshot::capture(engine, host, game)?;
        let payload = GameSaveFile {
            header,
            engine: Engine::from_persisted_state(snapshot.engine),
            sound: snapshot.sound.into_runtime(),
            game_persistent: snapshot.game_persistent,
        };
        payload.validate_current_schema()?;
        let identity = NEXT_CHECKPOINT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| anyhow::anyhow!("session restart identity space exhausted"))?;
        Ok(Self {
            payload,
            session_identity: Some(ReplaySaveIdentity::SessionRestart(identity)),
        })
    }

    /// Attach the restart's recording boundary without changing its immutable
    /// runtime payload or process-local identity.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn record_replay_boundary(
        &mut self,
        recording: &crate::replay_service::ReplayRecordingControl,
    ) -> Result<()> {
        recording.attach_save_boundary(&mut self.payload)
    }
}

// ─── Full save file ──────────────────────────────────────────────────

/// A complete game save file.
///
/// Logical layout: header, then engine state (which owns the campaign),
/// plus the host-owned `SoundManager` (volumes, muted state) that also
/// round-trips across saves.  The thumbnail image is handled separately
/// by `SaveGameManager`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameSaveFile {
    pub header: SaveHeader,
    /// Full engine snapshot (via the serde-transparent `Engine` wrapper).
    /// Includes campaign, entities, RNG, script heaps, and every other
    /// non-`#[serde(skip)]` field on `EngineInner`.  Static level data
    /// (level grid, sight obstacles, script bytecode) is skipped and
    /// attached from validated immutable assets by [`Engine::restore_from_snapshot`].
    pub engine: Engine,
    /// Host-side sound manager state. Split from the engine because
    /// `SoundManager` lives in robin_rs (drives Kira), while
    /// the sim-state portion of sound is inside `EngineInner::sound_sim`.
    pub sound: SoundManager,
    /// Host-side persistent Game flags (campaign-map display state,
    /// widget-enable booleans, men-to-blazon mode).
    pub game_persistent: GamePersistentState,
}

// `Engine` deliberately has no `Debug` (its inner graph is snapshot/state-hash
// only), so this prints the save header and marks the rest omitted instead of
// deriving — mirroring `PreparedGameSave` above.
impl std::fmt::Debug for GameSaveFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameSaveFile")
            .field("header", &self.header)
            .finish_non_exhaustive()
    }
}

/// The serialized owners of [`robin_engine::coop::CoopRules`] in a save
/// payload, with whether the owner is mandatory. Enumerated from the engine
/// graph, not by key-name recursion: an owner added to the graph must be added
/// here.
const COOP_RULE_POINTERS: &[(&str, bool)] = &[
    ("/engine/control/sim_config/coop", true),
    ("/engine/control/mission_start_sim_config/coop", true),
    (
        "/engine/mission_domain/campaign/pre_mission_sim_config/coop",
        false,
    ),
    (
        "/engine/mission_domain/campaign/pre_mission_snapshot/pre_mission_sim_config/coop",
        false,
    ),
];

/// One migration step: decode `save` from the version before the target into
/// the target's schema.
type SaveMigration = fn(&serde_json::Value, &mut GameSaveFile) -> Result<()>;

/// Decode `save` from `from` into the current schema.
///
/// The chain carries each step's migration (`SaveFormatVersion::next`), so
/// adding a version without its migration does not compile.
fn migrate_to_current(
    document: &serde_json::Value,
    save: &mut GameSaveFile,
    from: SaveFormatVersion,
) -> Result<()> {
    let mut version = from;
    while let Some((next, migration)) = version.next() {
        migration(document, save)?;
        version = next;
    }
    Ok(())
}

/// v96 predates exact team selection (`84414ef00`): `CoopRules.team` was not
/// serialized, so the party was always automatic.
///
/// The current graph reproduces that behaviour through `CoopRules::default`
/// (`team = [0; MAX_PLAYERS]`), so this migration asserts the boundary instead
/// of rewriting the payload: a v96 document must not carry a selected team or
/// cooperative campaign data, and the decoded owners must hold exactly the
/// v96 semantics. A re-serialized v96 save writes the decoded automatic party
/// back as an explicit all-zero team, which is the same v96 behaviour and is
/// therefore accepted. A future bump that makes a v96 field required needs a
/// real migration arm here.
fn migrate_96_to_97(document: &serde_json::Value, save: &mut GameSaveFile) -> Result<()> {
    use robin_engine::coop::{CoopRules, MAX_PLAYERS};

    for &(pointer, required) in COOP_RULE_POINTERS {
        match document.pointer(pointer) {
            None | Some(serde_json::Value::Null) if required => {
                bail!("version 96 save is missing the required CoopRules owner at {pointer}")
            }
            None | Some(serde_json::Value::Null) => {}
            Some(owner) if owner.is_object() => {}
            Some(_) => {
                bail!("version 96 save has a non-object CoopRules owner at {pointer}")
            }
        }
    }
    if document
        .pointer("/header/cooperative_campaign")
        .is_some_and(|value| !value.is_null())
    {
        bail!("version 96 save carries the version 99 cooperative campaign header");
    }

    let automatic_party = [0; MAX_PLAYERS];
    let campaign = save.engine.campaign();
    let mut owners: Vec<(&str, CoopRules)> = vec![
        ("control.sim_config.coop", save.engine.sim_config().coop),
        (
            "control.mission_start_sim_config.coop",
            save.engine.mission_start_simulation().1.coop,
        ),
    ];
    if let Some(config) = campaign.pre_mission_sim_config {
        owners.push((
            "mission_domain.campaign.pre_mission_sim_config.coop",
            config.coop,
        ));
    }
    if let Some(snapshot) = campaign.pre_mission_snapshot.as_ref()
        && let Some(config) = snapshot.pre_mission_sim_config
    {
        owners.push((
            "mission_domain.campaign.pre_mission_snapshot.pre_mission_sim_config.coop",
            config.coop,
        ));
    }
    for (owner, rules) in owners {
        if rules.team != automatic_party {
            bail!(
                "version 96 save decoded a selected team at {owner}: {:?}; v96 has no team field",
                rules.team
            );
        }
        if rules.campaign {
            bail!("version 96 save decoded a cooperative campaign at {owner}");
        }
    }
    if save.header.cooperative_campaign.is_some() {
        bail!("version 96 save decoded a cooperative campaign header");
    }

    // D30/RH-028: the offmap budget/entries and the coop-pause triple were
    // added after v96 (additive `#[serde(default)]` fields, no_required at
    // decode). A v96 document must not carry them: a nonzero or present
    // value there means the document is mislabelled — it is a newer
    // document wearing the v96 label, and its budget would silently
    // replace the re-derivation from authored mission data that the
    // restore path performs for genuine v96 saves (see `prepare_snapshot`).
    for pointer in [
        "/engine/ai/global/offmap_entries",
        "/engine/ai/global/offmap_budget",
        "/engine/control/simulation_gates/coop_pause_active",
        "/engine/control/simulation_gates/coop_pause_frame",
        "/engine/control/simulation_gates/coop_pause_decision_id",
    ] {
        if let Some(value) = document.pointer(pointer)
            && !value.is_null()
        {
            bail!("version 96 save carries a post-v96 field at {pointer}; mislabelled document");
        }
    }
    Ok(())
}

/// Encoded immutable runtime fields shared by publications of one capture.
/// Only the small slot header is serialized again for a Continue mirror.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SerializedSave {
    header: SaveHeader,
    engine: Box<serde_json::value::RawValue>,
    sound: Box<serde_json::value::RawValue>,
    game_persistent: Box<serde_json::value::RawValue>,
}
impl SerializedSave {
    pub(crate) fn new(save: &GameSaveFile) -> Result<Self> {
        Ok(Self {
            header: save.header.clone(),
            engine: serde_json::value::to_raw_value(&save.engine)?,
            sound: serde_json::value::to_raw_value(&save.sound)?,
            game_persistent: serde_json::value::to_raw_value(&save.game_persistent)?,
        })
    }
    pub(crate) fn encode(&self, display_text: &str) -> Result<Vec<u8>> {
        // Borrow the encoded fields: neither cloning nor serializing engine
        // state is necessary to publish a differently named slot.
        #[derive(Serialize, Deserialize)]
        struct Publication<'a> {
            header: SaveHeader,
            #[serde(borrow)]
            engine: &'a serde_json::value::RawValue,
            #[serde(borrow)]
            sound: &'a serde_json::value::RawValue,
            #[serde(borrow)]
            game_persistent: &'a serde_json::value::RawValue,
        }
        let mut header = self.header.clone();
        header.display_text = display_text.to_owned();
        let payload = serde_json::to_string_pretty(&Publication {
            header,
            engine: &self.engine,
            sound: &self.sound,
            game_persistent: &self.game_persistent,
        })?;
        seal_document(payload)
    }
}

// ─── Save storage envelope ──────────────────────────────────────────

/// Version of the storage envelope, independent of the save schema inside it.
pub(crate) const SAVE_ENVELOPE_VERSION: u32 = 1;

/// Storage envelope around one save payload.
///
/// `version` is the envelope version, never the save schema; `sha256` covers
/// the exact payload bytes, so verification never re-serializes a typed value.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveEnvelope<'a> {
    version: u32,
    sha256: String,
    #[serde(borrow)]
    payload: &'a serde_json::value::RawValue,
}

/// Which of the two accepted save document shapes one text is.
enum SaveDocumentShape {
    /// A bare save payload: a pre-envelope file or a browser blob payload.
    Bare,
    /// The storage envelope around a save payload.
    Envelope,
}

/// Decide the document shape from the first `header` or `payload` field.
///
/// The visitor records that first decisive field, then drains the rest of
/// the map with `IgnoredAny`: serde_json requires `visit_map` to consume
/// the whole object before `end_map` runs, and an early return would make
/// every multi-field document fail with a trailing-characters error. The
/// drain skips values without materializing them; the full typed parse
/// that follows owns payload validation.
fn probe_save_document(json: &str) -> Result<SaveDocumentShape> {
    struct ShapeProbe;

    impl<'de> Visitor<'de> for ShapeProbe {
        type Value = SaveDocumentShape;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a save document")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut shape: Option<SaveDocumentShape> = None;
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "header" => {
                        map.next_value::<IgnoredAny>()?;
                        shape.get_or_insert(SaveDocumentShape::Bare);
                    }
                    "payload" => {
                        map.next_value::<IgnoredAny>()?;
                        shape.get_or_insert(SaveDocumentShape::Envelope);
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(shape.unwrap_or(SaveDocumentShape::Bare))
        }
    }

    serde_json::Deserializer::from_str(json)
        .deserialize_map(ShapeProbe)
        .context("parsing save file")
}

/// Probe one save payload for its header without materializing the document.
fn probe_header(json: &str) -> Result<&serde_json::value::RawValue> {
    struct HeaderProbe;

    impl<'de> Visitor<'de> for HeaderProbe {
        type Value = Option<&'de serde_json::value::RawValue>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a save payload")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut header = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == "header" && header.is_none() {
                    header = Some(map.next_value::<&'de serde_json::value::RawValue>()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(header)
        }
    }

    let header = serde_json::Deserializer::from_str(json)
        .deserialize_map(HeaderProbe)
        .context("parsing save file")?;
    header.ok_or_else(|| anyhow::anyhow!("save file has no header"))
}

/// Read only the declared version out of one header document.
///
/// `None` means the header has no `version` field; a wrong type is the
/// deserializer's error under the same context the old `Value` path used.
fn probe_header_version(header: &serde_json::value::RawValue) -> Result<Option<u32>> {
    struct VersionProbe;

    impl<'de> Visitor<'de> for VersionProbe {
        type Value = Option<u32>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a save header")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut version = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == "version" && version.is_none() {
                    version = Some(map.next_value::<u32>()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(version)
        }
    }

    serde_json::Deserializer::from_str(header.get())
        .deserialize_map(VersionProbe)
        .context("parsing save header version")
}

/// Seal one serialized payload in the storage envelope.
fn seal_document(payload: String) -> Result<Vec<u8>> {
    if payload.len() > SAVE_DOCUMENT_BYTES {
        return Err(PersistenceInputError::TooLarge {
            artifact: "save file",
            limit: SAVE_DOCUMENT_BYTES,
            actual: payload.len() as u64,
        }
        .into());
    }
    let sha256 = hex::encode(Sha256::digest(payload.as_bytes()));
    let payload = serde_json::value::RawValue::from_string(payload)
        .context("storing save payload as raw JSON")?;
    let envelope = SaveEnvelope {
        version: SAVE_ENVELOPE_VERSION,
        sha256,
        payload: &payload,
    };
    let bytes = serde_json::to_vec(&envelope).context("serializing save envelope")?;
    if bytes.len() > SAVE_DOCUMENT_BYTES {
        return Err(PersistenceInputError::TooLarge {
            artifact: "save file",
            limit: SAVE_DOCUMENT_BYTES,
            actual: bytes.len() as u64,
        }
        .into());
    }
    Ok(bytes)
}

impl GameSaveFile {
    /// Test-only convenience for snapshots that do not exercise host-owned
    /// persistent game flags. Production saves must use
    /// [`capture_with_game`](Self::capture_with_game) so a valid-looking v49
    /// payload can never silently substitute default persistent state.
    #[cfg(test)]
    pub fn capture(engine: &Engine, host: &Host, mission_id: u32, display_text: String) -> Self {
        let provenance = SaveProvenance::new(
            format!("Test Mission {mission_id}"),
            0,
            "Test Player".to_string(),
        )
        .expect("valid test save provenance");
        Self {
            header: SaveHeader::new(
                mission_id,
                robin_engine::mission_assets::MissionAssetDescriptor::built_in(
                    format!("TestMission{mission_id}"),
                    format!("TestMap{mission_id}"),
                    format!("TestMap{mission_id}"),
                )
                .expect("valid test mission asset descriptor"),
                display_text,
                provenance,
            )
            .expect("test clock must produce a Unix timestamp"),
            engine: engine.clone(),
            sound: host.audio.sound.clone(),
            game_persistent: GamePersistentState::default(),
        }
    }

    /// Build a production save while snapshotting the required host-side
    /// `GamePersistentState`.
    ///
    /// This only constructs and validates the snapshot; it never writes to a
    /// recorder. Save workflows must explicitly attach a replay boundary before
    /// publishing. Mirroring a loaded or already captured save must reuse that
    /// payload instead of capturing it again on the active recording timeline.
    pub fn capture_with_game(
        engine: &Engine,
        host: &Host,
        game: &crate::game::Game,
        mission_id: u32,
        mission_assets: robin_engine::mission_assets::MissionAssetDescriptor,
        display_text: String,
        provenance: SaveProvenance,
    ) -> Result<Self> {
        let mut game_persistent = game.persistent.clone();
        game_persistent.draw_hidden = host.frontend.input.feedback.draw_hidden;
        let mut header = SaveHeader::new(mission_id, mission_assets, display_text, provenance)?;
        header.cooperative_campaign = engine
            .sim_config()
            .coop
            .campaign
            .then_some(engine.sim_config().coop);
        let save = Self {
            header,
            engine: engine.clone(),
            sound: host.audio.sound.clone(),
            game_persistent,
        };
        save.validate_current_schema()?;
        Ok(save)
    }

    /// Identity of the serialized runtime payload, excluding header metadata.
    pub(crate) fn replay_identity(&self) -> Result<ReplaySaveIdentity> {
        replay_save_identity(&self.engine, &self.sound, &self.game_persistent)
    }

    /// Apply a save file to the engine, replacing it wholesale.
    ///
    /// Test-only adapter for fixtures without a live `Game`. Production uses
    /// [`apply_to_with_game`](Self::apply_to_with_game), which prepares the
    /// Engine against immutable assets before replacing the live world and
    /// restores all host-owned persistent flags through one shared path.
    #[cfg(test)]
    fn apply_to(
        self,
        engine: &mut Engine,
        host: &mut Host,
        assets: &LevelAssets,
    ) -> std::result::Result<(), SnapshotRestoreError> {
        // Fixture-only partial application. Production always restores the
        // persistent Game owner through the complete runtime snapshot path.
        let mut game = crate::game::Game::default();
        self.apply_to_with_game(engine, host, &mut game, assets)
    }

    /// Apply a save file to the engine *and* restore the host-side
    /// `GamePersistentState` (men-to-blazon conversion, campaign-map
    /// display state, and widget-enable bools).
    pub fn apply_to_with_game(
        self,
        engine: &mut Engine,
        host: &mut Host,
        game: &mut crate::game::Game,
        assets: &LevelAssets,
    ) -> std::result::Result<(), SnapshotRestoreError> {
        apply_restored_mission(
            self.engine,
            self.sound,
            self.game_persistent,
            engine,
            host,
            game,
            assets,
        )
    }

    /// Write the save file to disk as JSON.
    ///
    /// Only the current schema is written. A loaded save from an older
    /// supported version keeps its source version for catalog identity, so it
    /// is refused here instead of being re-written under a stale label.
    pub fn write_to(&self, path: &Path) -> Result<()> {
        self.validate_current_schema()?;
        if self.header.version != SAVE_FORMAT_VERSION {
            bail!(
                "save payload is not the current schema: expected version {SAVE_FORMAT_VERSION}, got {}",
                self.header.version
            );
        }
        let bytes = self.encode_storage()?;
        atomic_write(path, &bytes).with_context(|| format!("writing save file {}", path.display()))
    }

    /// The exact bytes one native save file holds: the pretty payload inside
    /// the versioned, checksummed storage envelope. Publication receipts hash
    /// these bytes, so one function must produce them.
    pub(crate) fn encode_storage(&self) -> Result<Vec<u8>> {
        let payload = serde_json::to_string_pretty(self).context("serializing save file")?;
        seal_document(payload)
    }

    /// Read a save file from disk.
    pub fn read_from(path: &Path) -> Result<Self> {
        let json = crate::persistence_input::read_utf8(path, SAVE_DOCUMENT_BYTES, "save file")
            .with_context(|| format!("reading save file {}", path.display()))?;
        // Decode errors are already named by the contract; wrapping them with
        // the path would change the exact header-rejection text callers match.
        Self::decode_persisted(&json)
    }

    /// Decode the exact same payload representation `read_from` accepts, from
    /// bytes already in memory (browser localStorage slots).
    #[cfg(any(test, target_arch = "wasm32"))]
    pub(crate) fn decode_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > SAVE_DOCUMENT_BYTES {
            return Err(PersistenceInputError::TooLarge {
                artifact: "save bytes",
                limit: SAVE_DOCUMENT_BYTES,
                actual: bytes.len() as u64,
            }
            .into());
        }
        let json = std::str::from_utf8(bytes).map_err(|_| PersistenceInputError::NotUtf8 {
            artifact: "save bytes",
        })?;
        Self::decode_persisted(json)
    }

    /// Decode one save document in either accepted shape: a bare payload (the
    /// save-compatibility contract) or the storage envelope around one.
    pub(crate) fn decode_persisted(json: &str) -> Result<Self> {
        match probe_save_document(json)? {
            SaveDocumentShape::Bare => Self::decode_payload(json),
            SaveDocumentShape::Envelope => {
                let envelope: SaveEnvelope<'_> =
                    serde_json::from_str(json).context("parsing save envelope")?;
                if envelope.version != SAVE_ENVELOPE_VERSION {
                    return Err(PersistenceInputError::UnsupportedEnvelopeVersion {
                        artifact: "save file",
                        version: envelope.version,
                        expected: SAVE_ENVELOPE_VERSION,
                    }
                    .into());
                }
                validate_sha256_text("save file", &envelope.sha256)?;
                verify_sha256(
                    "save file",
                    &envelope.sha256,
                    envelope.payload.get().as_bytes(),
                )?;
                Self::decode_payload(envelope.payload.get())
            }
        }
    }

    /// Preflight the header from the payload text, then decode the payload once.
    fn decode_payload(json: &str) -> Result<Self> {
        let header_document = probe_header(json)?;
        // Reject a version this build has no schema for before asking serde to
        // decode its payload. This keeps version errors precise while still
        // making every field in the current header structurally mandatory.
        let raw_version = probe_header_version(header_document)?
            .ok_or_else(|| anyhow::anyhow!("save header has no version"))?;
        let source_version = SaveFormatVersion::from_u32(raw_version)?;
        let header: SaveHeader =
            serde_json::from_str(header_document.get()).context("parsing save header")?;
        header.validate()?;
        // Decode the payload from the original stream so ordered sequence maps
        // retain their persisted execution order, and record every field the
        // current graph does not own.
        let mut unknown = Vec::new();
        let mut deserializer = serde_json::Deserializer::from_str(json);
        let mut save: Self =
            serde_ignored::deserialize(&mut deserializer, |path| unknown.push(path.to_string()))
                .context("parsing save payload")?;
        // The typed parse stops at the closing brace; the probe above
        // deliberately does not check the tail, so this parse owns it.
        deserializer.end().context("parsing save payload")?;
        // Genuine v96 saves carry three `engine.ai.global` keys removed at
        // v97, all always serialized there: the presentation-only toggles
        // (RH-026, `#[serde(skip)]` — a present value must never restore
        // into live state) and `door_rally_points` (deleted outright in
        // 5ecf366bd). Tolerate exactly those legacy keys at this boundary —
        // by source version and pointer — so `migrate_96_to_97` can run.
        // Every other unknown field, and these keys in any other version,
        // still fails below.
        const V96_REMOVED_AI_GLOBAL_KEYS: &[&str] = &[
            "engine.ai.global.attribute_display",
            "engine.ai.global.door_rally_points",
            "engine.ai.global.speech_display",
        ];
        let unknown: Vec<String> = if source_version == SaveFormatVersion::V96 {
            unknown
                .into_iter()
                .filter(|path| !V96_REMOVED_AI_GLOBAL_KEYS.contains(&path.as_str()))
                .collect()
        } else {
            unknown
        };
        if let Some(first) = unknown.first() {
            bail!(
                "save payload has unknown field at {first} (all: {})",
                unknown.join(", ")
            );
        }
        if source_version != SaveFormatVersion::CURRENT {
            // Only a document that needs migrating pays for the untyped tree:
            // the migration chain inspects the raw document by JSON pointer.
            let document: serde_json::Value =
                serde_json::from_str(json).context("parsing save file")?;
            migrate_to_current(&document, &mut save, source_version)?;
        }
        save.engine
            .campaign()
            .validate_history_schema()
            .map_err(anyhow::Error::msg)
            .context("validating campaign history")?;
        save.validate_current_schema()?;
        Ok(save)
    }

    /// Validate cross-field invariants that require both the header and the
    /// authoritative engine snapshot. The header may carry any supported
    /// source version: a loaded save keeps its version for catalog identity,
    /// while [`write_to`](Self::write_to) refuses to write a non-current one.
    pub fn validate_current_schema(&self) -> Result<()> {
        self.header.validate()?;
        self.validate_payload_integrity()
    }

    fn validate_payload_integrity(&self) -> Result<()> {
        let package = self.engine.spellforge_package();
        if let Some(package) = package.as_deref() {
            package
                .validate_wire()
                .map_err(|error| anyhow::anyhow!("invalid save Spellforge package: {error}"))?;
        }
        self.header
            .mission_assets
            .validate_spellforge_package(package.as_deref())
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

// ─── Save directory resolution ───────────────────────────────────────

/// Well-known filenames for special save slots:
///
/// - `CONTINUE`   — auto-save after success
/// - `QUICK`      — F5 quick save
/// - `EX_QUICK`   — previous quick save
/// - `RESTART`    — pre-restart snapshot
/// - `SHERWOOD`   — Sherwood map checkpoint
pub mod special_slots {
    pub const CONTINUE: &str = "Continue";
    pub const QUICK: &str = "QuickSave";
    pub const EX_QUICK: &str = "ExQuickSave";
    pub const RESTART: &str = "Restart";
    pub const SHERWOOD: &str = "Sherwood";
}

/// Resolve the per-install save-game *root* directory. This is the folder that
/// holds `profiles.json`, `keyconfigs.json`, and one `Profile_NNN/`
/// subdirectory per player profile.
///
/// Priority (first hit wins):
///   1. `ROBINHOOD_SAVE_DIR` environment variable (for tests / portable installs)
///   2. `<install root>/saves` — `ROBINHOOD_INSTALL_HOME` when set, otherwise
///      the platform data directory's `robin_hood` folder
///
/// `None` when neither names a directory; the caller reports the absence
/// instead of falling back to a path relative to the process's cwd. The
/// returned directory is *not* created automatically; the caller creates it on
/// first write via `fs::create_dir_all`.
pub fn default_save_directory() -> Option<PathBuf> {
    crate::install_home::save_root()
}

/// Name of the per-profile save subdirectory: `Profile_%03lu` against
/// the profile's stable id.
pub fn profile_save_subdirectory(profile_id: u32) -> String {
    format!("Profile_{profile_id:03}")
}

/// Full save directory for a specific profile — `<root>/Profile_NNN`, or `None`
/// when no install root exists.
pub fn save_directory_for_profile(profile_id: u32) -> Option<PathBuf> {
    default_save_directory().map(|root| root.join(profile_save_subdirectory(profile_id)))
}

// ─── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[test]
    fn optional_atomic_copy_only_skips_missing_sources() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.png");
        let destination = directory.path().join("destination.png");
        std::fs::write(&destination, b"old thumbnail").unwrap();
        assert!(!super::atomic_copy_if_exists(&source, &destination).unwrap());
        assert_eq!(std::fs::read(&destination).unwrap(), b"old thumbnail");

        std::fs::write(&source, b"new thumbnail").unwrap();
        assert!(super::atomic_copy_if_exists(&source, &destination).unwrap());
        assert_eq!(std::fs::read(&destination).unwrap(), b"new thumbnail");

        // A non-directory source component is an error, not optional absence.
        assert!(super::atomic_copy_if_exists(&source.join("child"), &destination).is_err());
        assert!(super::atomic_copy_if_exists(directory.path(), &destination).is_err());
        // Publication failures must not be swallowed by the source policy.
        assert!(super::atomic_copy_if_exists(&source, &destination.join("child")).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"new thumbnail");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn atomic_publication_collision_keeps_targets_and_removes_staging() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("save.json");
        super::atomic_write_new(&destination, b"original").unwrap();
        let error = super::atomic_write_new(&destination, b"replacement").unwrap_err();
        assert!(error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
        }));
        assert_eq!(std::fs::read(&destination).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        let occupied_directory = directory.path().join("occupied.json");
        std::fs::create_dir(&occupied_directory).unwrap();
        let sentinel = occupied_directory.join("keep");
        std::fs::write(&sentinel, b"unrelated").unwrap();
        assert!(super::atomic_write(&occupied_directory, b"replacement").is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn atomic_copy_preserves_bytes_and_keeps_destination_on_missing_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.json");
        let destination = directory.path().join("destination.json");
        for size in [0, 1, 8193, 131_072] {
            let bytes: Vec<_> = (0..size).map(|index| (index % 251) as u8).collect();
            std::fs::write(&source, &bytes).unwrap();
            super::atomic_copy(&source, &destination).unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), bytes);
            super::atomic_copy(&destination, &destination).unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        }
        let before = std::fs::read(&destination).unwrap();
        assert!(super::atomic_copy(&directory.path().join("missing"), &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), before);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn atomic_stream_failure_keeps_old_destination_and_retires_stage() {
        use std::io::Read;
        #[derive(serde::Serialize, serde::Deserialize)]
        struct FailedRead;
        impl Read for FailedRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected source failure"))
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("save.json");
        std::fs::write(&destination, b"old payload").unwrap();
        let input = (&b"partial new payload"[..]).chain(FailedRead);
        let error = super::atomic_write_with_policy(&destination, input, true).unwrap_err();
        assert!(format!("{error:#}").contains("injected source failure"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"old payload");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    use super::*;
    use crate::persistence_input::{
        PersistenceInputError, SAVE_DOCUMENT_BYTES, THUMBNAIL_PNG_BYTES,
    };
    use tempfile::tempdir;

    fn test_provenance() -> SaveProvenance {
        SaveProvenance::new("Test Mission".into(), 7, "Alice".into()).unwrap()
    }

    fn test_mission_assets() -> robin_engine::mission_assets::MissionAssetDescriptor {
        robin_engine::mission_assets::MissionAssetDescriptor::built_in(
            "TestMission",
            "TestMap",
            "TestMap",
        )
        .unwrap()
    }

    use robin_engine::test_support::fresh_engine;

    #[test]
    #[ignore = "requires a captured native QuickSave via ROBIN_REPLAY_LOAD_SAVE_FIXTURE"]
    fn inspect_native_replay_load_save_projection() {
        let path = std::env::var_os("ROBIN_REPLAY_LOAD_SAVE_FIXTURE")
            .expect("set ROBIN_REPLAY_LOAD_SAVE_FIXTURE to the original QuickSave.json");
        let save = GameSaveFile::read_from(Path::new(&path)).expect("read original native save");
        let original_bytes = fs::read(Path::new(&path)).expect("read original JSON bytes");
        let direct: GameSaveFile = serde_json::from_slice(&original_bytes)
            .expect("decode original payload directly without Value sorting");
        let original: serde_json::Value =
            serde_json::from_slice(&original_bytes).expect("parse original JSON");
        let legacy: GameSaveFile = serde_json::from_value(original.clone())
            .expect("reproduce the old key-sorting decoder");
        let marker = std::env::var("ROBIN_REPLAY_LOAD_MARKER_HASH")
            .expect("set ROBIN_REPLAY_LOAD_MARKER_HASH to the recorded pre-save hash in hex");
        let marker = u64::from_str_radix(&marker, 16).expect("hex marker hash");
        let loaded_hash = robin_engine::replay::state_hash(&save.engine);
        let legacy_hash = robin_engine::replay::state_hash(&legacy.engine);
        eprintln!(
            "decoded save timeline={} direct_hash={:016x} loaded_hash={loaded_hash:016x} legacy_value_hash={legacy_hash:016x}",
            save.engine.frame_counter(),
            robin_engine::replay::state_hash(&direct.engine),
        );
        assert_eq!(
            loaded_hash, marker,
            "typed payload retains recorded pre-save state"
        );
        assert_ne!(
            legacy_hash, marker,
            "fixture must reproduce the old decoder's order loss"
        );
        let bytes = serde_json::to_vec(&save).expect("serialize decoded save");
        // Compare every frozen wire field/value independently of this branch's
        // constructors. Whole-document byte equality is invalid even on the old
        // implementation: SequenceData::Generic.properties is a HashMap whose
        // iteration order changes on decode. The external marker above and the
        // populated sequence-order regression separately protect ordered maps.
        // Value is only an assertion oracle, never a restoration input here.
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            original,
            "typed persistence must preserve every frozen save JSON field/value"
        );
        let projected =
            Engine::from_persisted_state(save.engine.capture_persisted_state().unwrap());
        assert_eq!(robin_engine::replay::state_hash(&projected), marker);
        assert_eq!(
            serde_json::to_vec(&projected).unwrap(),
            serde_json::to_vec(&save.engine).unwrap()
        );
        let decoded: GameSaveFile = serde_json::from_slice(&bytes).expect("decode save payload");
        assert_eq!(
            robin_engine::replay::state_hash(&save.engine),
            robin_engine::replay::state_hash(&decoded.engine),
            "a decoded save must be stable under another persistence round trip"
        );
    }

    #[test]
    fn header_validate_ok() {
        let header = SaveHeader::new(
            42,
            test_mission_assets(),
            "My Save".into(),
            test_provenance(),
        )
        .unwrap();
        assert_eq!(header.magic, SAVE_MAGIC);
        assert_eq!(header.version, SAVE_FORMAT_VERSION);
        assert_eq!(header.mission_id, 42);
        assert_eq!(header.display_text, "My Save");
        assert!(!header.multiplayer_diagnostic);
        assert_eq!(header.provenance, test_provenance());
        header.validate().unwrap();
    }

    #[test]
    fn payload_header_reader_stops_at_the_header() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.json");
        let header = SaveHeader::new(
            42,
            test_mission_assets(),
            "Header only".into(),
            test_provenance(),
        )
        .unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({ "header": header.clone() })).unwrap(),
        )
        .unwrap();
        let read = SaveHeader::read_from_payload(&path).unwrap();
        assert_eq!(read.mission_id, 42);
        assert_eq!(read.provenance, test_provenance());

        // The body is drained, not materialized, and content after the
        // closing brace is never examined: a garbage tail past the object
        // (which a full load rejects via its end check) is tolerated here.
        let mut truncated = std::fs::read(&path).unwrap();
        truncated.extend_from_slice(b", not valid payload");
        std::fs::write(&path, &truncated).unwrap();
        assert!(SaveHeader::read_from_payload(&path).is_ok());

        // A document without a header is a named error, not an empty header.
        std::fs::write(&path, br#"{"engine": {}}"#).unwrap();
        let error = SaveHeader::read_from_payload(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("save file has no header"),
            "{error:#}"
        );

        // An incompatible payload version remains readable as a header: the
        // version is reported when the slot is selected for loading.
        let mut newer = header;
        newer.version = SAVE_FORMAT_VERSION + 3;
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({ "header": newer })).unwrap(),
        )
        .unwrap();
        assert_eq!(
            SaveHeader::read_from_payload(&path).unwrap().version,
            SAVE_FORMAT_VERSION + 3
        );
    }

    #[test]
    fn current_native_header_without_provenance_is_rejected() {
        let mut value = serde_json::to_value(
            SaveHeader::new(
                42,
                test_mission_assets(),
                "Missing provenance".into(),
                test_provenance(),
            )
            .unwrap(),
        )
        .unwrap();
        value
            .as_object_mut()
            .expect("header JSON object")
            .remove("provenance");

        let error = serde_json::from_value::<SaveHeader>(value).unwrap_err();
        assert!(error.to_string().contains("missing field `provenance`"));
    }

    #[test]
    fn current_native_header_without_diagnostic_authority_is_rejected() {
        let mut value = serde_json::to_value(
            SaveHeader::new(
                42,
                test_mission_assets(),
                "Missing diagnostic marker".into(),
                test_provenance(),
            )
            .unwrap(),
        )
        .unwrap();
        value
            .as_object_mut()
            .expect("header JSON object")
            .remove("multiplayer_diagnostic");

        let error = serde_json::from_value::<SaveHeader>(value).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing field `multiplayer_diagnostic`")
        );
    }

    #[test]
    fn current_native_header_without_mission_assets_is_rejected() {
        let mut value = serde_json::to_value(
            SaveHeader::new(
                42,
                test_mission_assets(),
                "Missing mission assets".into(),
                test_provenance(),
            )
            .unwrap(),
        )
        .unwrap();
        value
            .as_object_mut()
            .expect("header JSON object")
            .remove("mission_assets");

        let error = serde_json::from_value::<SaveHeader>(value).unwrap_err();
        assert!(error.to_string().contains("missing field `mission_assets`"));
    }

    #[test]
    fn provenance_rejects_missing_real_names() {
        assert!(SaveProvenance::new("".into(), 7, "Alice".into()).is_err());
        assert!(SaveProvenance::new("Mission".into(), 7, "".into()).is_err());
        assert!(SaveProvenance::new("Mission".into(), 7, "   ".into()).is_err());
    }

    #[test]
    fn replay_identity_stringifies_structured_map_keys() {
        let value = std::collections::BTreeMap::from([((1_u32, 2_u32), 3_u32)]);

        let first = replay_identity_digest(&value).expect("structured-key identity");
        let second = replay_identity_digest(&value).expect("stable structured-key identity");

        assert_eq!(first, second);
    }

    #[test]
    fn header_rejects_bad_magic() {
        let mut header =
            SaveHeader::new(0, test_mission_assets(), String::new(), test_provenance()).unwrap();
        header.magic = "XXXX".into();
        assert!(header.validate().is_err());
    }

    #[test]
    fn header_rejects_bad_version() {
        let mut header =
            SaveHeader::new(0, test_mission_assets(), String::new(), test_provenance()).unwrap();
        header.version = SAVE_FORMAT_VERSION + 999;
        assert!(header.validate().is_err());
    }

    #[test]
    fn header_rejects_zero_mission_id() {
        let header =
            SaveHeader::new(0, test_mission_assets(), String::new(), test_provenance()).unwrap();
        assert_eq!(
            header.validate().unwrap_err().to_string(),
            "invalid save mission ID: zero is not a valid mission"
        );
    }

    /// The `CoopRules` field set serialized at v96, from
    /// `git show c64fe2e5a:crates/robin_engine/src/coop.rs`:
    /// `team` is the v97 addition and `campaign` the v99 one. The v96 document
    /// is projected onto the v96 schema, so this pins what survives.
    const V96_COOP_FIELDS: &[&str] = &[
        "assignments",
        "control",
        "duplicate_choices",
        "enemy_health_per_duplicate",
        "players",
    ];

    /// A version-96 document: a current capture projected onto the v96 field
    /// set in [`V96_SAVE_SCHEMA`], with the version label set to 96.
    ///
    /// The projection replaces a hand-written strip list: every key the v96
    /// source does not own is removed. It is not a genuine v96 capture -
    /// producing one requires building `c64fe2e5a` on a build host - but its
    /// shape comes from the v96 tree, not from the migration.
    fn version_96_document(save: GameSaveFile) -> serde_json::Value {
        let schema = HistoricalSaveSchema::version_96();
        let mut document = schema.project(serde_json::to_value(save).unwrap());
        document["header"]["version"] = serde_json::json!(96);
        document
    }

    /// The complete version-96 JSON field set, derived from `c64fe2e5a` by
    /// walking every serde-reachable type from `GameSaveFile`. The fixture
    /// records its own derivation; it cannot be regenerated by the gate
    /// because the v96 commit cannot be built here.
    const V96_SAVE_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/save-v96-schema.json"
    ));

    /// Prefix tree of the historical save field set. `*` is one sequence
    /// element or map value, `~` an unconstrained subtree, and a `!` child
    /// marks a field that is always serialized.
    struct HistoricalSaveSchema {
        root: serde_json::Value,
    }

    impl HistoricalSaveSchema {
        fn version_96() -> Self {
            let document: serde_json::Value =
                serde_json::from_str(V96_SAVE_SCHEMA).expect("v96 schema fixture is valid JSON");
            Self {
                root: document["schema"].clone(),
            }
        }

        /// Remove every key the historical schema does not own at its path.
        fn project(&self, value: serde_json::Value) -> serde_json::Value {
            Self::project_at(&self.root, value)
        }

        fn project_at(node: &serde_json::Value, value: serde_json::Value) -> serde_json::Value {
            if node.get("~").is_some() {
                return value;
            }
            match value {
                serde_json::Value::Object(map) => {
                    let fields = node.as_object().expect("v96 schema node");
                    if fields.is_empty() {
                        // The walker modelled no fields here; keep the value
                        // instead of erasing what it could not describe.
                        return serde_json::Value::Object(map);
                    }
                    let mut projected = serde_json::Map::new();
                    for (key, child) in map {
                        let field = fields.get(&key).or_else(|| fields.get("*"));
                        if let Some(field) = field {
                            projected.insert(key, Self::project_at(field, child));
                        }
                    }
                    serde_json::Value::Object(projected)
                }
                serde_json::Value::Array(values) => {
                    let Some(element) = node.get("*") else {
                        return serde_json::Value::Array(values);
                    };
                    serde_json::Value::Array(
                        values
                            .into_iter()
                            .map(|value| Self::project_at(element, value))
                            .collect(),
                    )
                }
                other => other,
            }
        }

        /// Every always-serialized v96 field missing from `document`.
        fn missing_required(&self, document: &serde_json::Value) -> Vec<String> {
            let mut missing = Vec::new();
            Self::audit(&self.root, document, &mut Vec::new(), &mut missing);
            missing
        }

        fn audit(
            node: &serde_json::Value,
            document: &serde_json::Value,
            path: &mut Vec<String>,
            missing: &mut Vec<String>,
        ) {
            if node.get("~").is_some() {
                return;
            }
            match document {
                serde_json::Value::Object(map) => {
                    let fields = node.as_object().expect("v96 schema node");
                    for (key, child) in map {
                        let Some(field) = fields.get(key).or_else(|| fields.get("*")) else {
                            continue;
                        };
                        path.push(key.clone());
                        Self::audit(field, child, path, missing);
                        path.pop();
                    }
                    for (key, field) in fields {
                        if key == "!" || key == "*" || map.contains_key(key) {
                            continue;
                        }
                        if field.get("!").is_some() {
                            let mut full = path.clone();
                            full.push(key.clone());
                            missing.push(full.join("."));
                        }
                    }
                }
                serde_json::Value::Array(values) => {
                    let Some(element) = node.get("*") else {
                        return;
                    };
                    for (index, value) in values.iter().enumerate() {
                        path.push(format!("[{index}]"));
                        Self::audit(element, value, path, missing);
                        path.pop();
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn version_96_schema_covers_the_current_save_graph() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let document = serde_json::to_value(GameSaveFile::capture(
            &engine,
            &host,
            7,
            "v96 schema".into(),
        ))
        .unwrap();
        let schema = HistoricalSaveSchema::version_96();
        let missing = schema.missing_required(&document);
        // These v96 fields were removed by design before v97 (RH-026
        // toggles 331edf326; rally list 5ecf366bd) and are load-tolerated
        // at the version-gated boundary in `decode_payload` (the toggles
        // stay `#[serde(skip)]` so a present value never restores), never
        // re-serialized. Any other missing field is a migration hole and
        // must fail here.
        const REMOVED_AT_V97: &[&str] = &[
            "engine.ai.global.attribute_display",
            "engine.ai.global.door_rally_points",
            "engine.ai.global.speech_display",
        ];
        let unexpected: Vec<&String> = missing
            .iter()
            .filter(|field| !REMOVED_AT_V97.contains(&field.as_str()))
            .collect();
        assert!(
            unexpected.is_empty(),
            "fields always serialized at v96 are no longer owned by the current graph: {unexpected:?}"
        );
        assert_eq!(
            missing.len(),
            REMOVED_AT_V97.len(),
            "every designed v97 removal must still be absent from current writes: {missing:?}"
        );
    }

    #[test]
    fn save_format_version_accepts_exactly_the_migration_chain() {
        assert_eq!(
            SaveFormatVersion::from_u32(96).unwrap(),
            SaveFormatVersion::V96
        );
        assert_eq!(
            SaveFormatVersion::from_u32(97).unwrap(),
            SaveFormatVersion::V97
        );
        for version in [0, 1, 95, 98, 99, 100, u32::MAX] {
            assert!(
                SaveFormatVersion::from_u32(version).is_err(),
                "{version} must not identify a schema"
            );
        }
        assert_eq!(
            SaveFormatVersion::from_u32(95).unwrap_err().to_string(),
            "unsupported save file version: expected 97, got 95"
        );
        assert_eq!(
            SaveFormatVersion::from_u32(98).unwrap_err().to_string(),
            "unsupported save file version: expected 97, got 98 (save is newer than this build)"
        );
        assert_eq!(SAVE_FORMAT_VERSION, 97);
    }

    #[test]
    fn migration_chain_is_contiguous() {
        let mut chain = vec![SaveFormatVersion::MIN_SUPPORTED];
        while let Some((next, _)) = chain.last().copied().unwrap().next() {
            chain.push(next);
        }
        assert_eq!(chain.first(), Some(&SaveFormatVersion::MIN_SUPPORTED));
        assert_eq!(chain.last(), Some(&SaveFormatVersion::CURRENT));
        assert_eq!(
            chain,
            (96..=97)
                .map(|version| SaveFormatVersion::from_u32(version).unwrap())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn version_96_fixture_migrates_deterministically() {
        let (mut engine, _) = fresh_engine();
        engine.test_set_frame_counter(12345);
        let host = Host::scratch(800.0, 600.0);
        let mut document = version_96_document(GameSaveFile::capture(
            &engine,
            &host,
            7,
            "v96 fixture".into(),
        ));
        // A genuine v96 save carries the three `ai.global` keys removed at
        // v97 (RH-026 toggles; rally list 5ecf366bd). The projected fixture
        // never writes them, so inject all three: the boundary must
        // tolerate them (not reject as unknown), the toggles must not
        // restore (`#[serde(skip)]` decodes to false), and the decoded
        // save must equal the same document without the legacy keys.
        let global = document["engine"]["ai"]["global"]
            .as_object_mut()
            .expect("v96 fixture ai.global object");
        global.insert("attribute_display".into(), serde_json::json!(true));
        global.insert("speech_display".into(), serde_json::json!(true));
        global.insert(
            "door_rally_points".into(),
            serde_json::json!([{ "position": { "x": 1.5 }, "door_index": 3 }]),
        );
        let directory = tempdir().unwrap();
        let path = directory.path().join("v96.json");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();

        let first = GameSaveFile::read_from(&path).expect("v96 save decodes through its migration");
        let second = GameSaveFile::read_from(&path).expect("v96 save decodes deterministically");
        assert_eq!(
            first.header.version, 96,
            "the decoded save keeps its source version: catalog identity compares against it"
        );
        assert_eq!(first.engine.frame_counter(), 12345);
        assert_eq!(
            first.engine.sim_config().coop.team,
            [0; robin_engine::coop::MAX_PLAYERS]
        );
        assert!(!first.engine.sim_config().coop.campaign);
        assert!(first.engine.sim_config().prevent_victory_in_combat);
        assert_eq!(first.header.cooperative_campaign, None);
        assert_eq!(
            first.replay_identity().unwrap(),
            second.replay_identity().unwrap()
        );
        assert_eq!(
            robin_engine::replay::state_hash(&first.engine),
            robin_engine::replay::state_hash(&second.engine)
        );
        // The injected legacy toggles must not restore into live state.
        assert!(!first.engine.ai_global().attribute_display);
        assert!(!first.engine.ai_global().speech_display);
        // And the three tolerated keys must change nothing else: the same
        // document without them decodes to the same save.
        let mut without_legacy = document.clone();
        let global = without_legacy["engine"]["ai"]["global"]
            .as_object_mut()
            .expect("v96 fixture ai.global object");
        for key in ["attribute_display", "speech_display", "door_rally_points"] {
            assert!(global.remove(key).is_some(), "injected {key}");
        }
        let plain_path = directory.path().join("v96-plain.json");
        fs::write(&plain_path, serde_json::to_vec(&without_legacy).unwrap()).unwrap();
        let plain =
            GameSaveFile::read_from(&plain_path).expect("v96 save without legacy keys decodes");
        assert_eq!(
            first.replay_identity().unwrap(),
            plain.replay_identity().unwrap()
        );
        assert_eq!(
            robin_engine::replay::state_hash(&first.engine),
            robin_engine::replay::state_hash(&plain.engine)
        );

        let (mut restored, restored_assets) = fresh_engine();
        let mut restored_host = Host::scratch(800.0, 600.0);
        let mut game = crate::game::Game::default();
        first
            .apply_to_with_game(
                &mut restored,
                &mut restored_host,
                &mut game,
                &restored_assets,
            )
            .expect("migrated v96 payload applies");
        assert_eq!(restored.frame_counter(), 12345);
    }

    #[test]
    fn version_96_fixture_coop_owners_match_the_v96_source() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let document = version_96_document(GameSaveFile::capture(
            &engine,
            &host,
            7,
            "v96 fixture".into(),
        ));
        // Every serialized `SimConfig` in the v96 save graph
        // (`c64fe2e5a`): the two control configs are mandatory, the campaign
        // restart image and its pre-mission snapshot are optional.
        for pointer in [
            "/engine/control/sim_config/coop",
            "/engine/control/mission_start_sim_config/coop",
        ] {
            let owner = document
                .pointer(pointer)
                .and_then(|owner| owner.as_object())
                .unwrap_or_else(|| panic!("v96 fixture must carry {pointer}"));
            let fields = owner.keys().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(fields.as_slice(), V96_COOP_FIELDS, "{pointer}");
        }
        for pointer in [
            "/engine/mission_domain/campaign/pre_mission_sim_config/coop",
            "/engine/mission_domain/campaign/pre_mission_snapshot/pre_mission_sim_config/coop",
        ] {
            match document.pointer(pointer) {
                None | Some(serde_json::Value::Null) => {}
                Some(owner) => {
                    let fields = owner
                        .as_object()
                        .expect(pointer)
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    assert_eq!(fields.as_slice(), V96_COOP_FIELDS, "{pointer}");
                }
            }
        }
        assert!(
            document.pointer("/header/cooperative_campaign").is_none(),
            "v96 has no cooperative campaign header"
        );
    }

    #[test]
    fn version_96_document_with_selected_team_is_rejected() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let mut document = serde_json::to_value(GameSaveFile::capture(
            &engine,
            &host,
            7,
            "mislabelled v96".into(),
        ))
        .unwrap();
        document["header"]["version"] = serde_json::json!(96);
        document["engine"]["control"]["sim_config"]["coop"]["team"] =
            serde_json::json!([b'R', 0, 0, 0, 0]);
        let directory = tempdir().unwrap();
        let path = directory.path().join("mislabelled.json");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let error = GameSaveFile::read_from(&path)
            .expect_err("a v96-labelled document carrying a selected team is rejected");
        assert!(
            format!("{error:#}").contains("version 96 save decoded a selected team"),
            "{error:#}"
        );
    }

    #[test]
    fn version_96_document_with_explicit_automatic_team_still_loads() {
        // Re-serializing a loaded v96 save writes its decoded automatic party
        // back as an explicit all-zero team; that is still v96 behaviour.
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let mut document = version_96_document(GameSaveFile::capture(
            &engine,
            &host,
            7,
            "round-tripped v96".into(),
        ));
        document["engine"]["control"]["sim_config"]["coop"]["team"] =
            serde_json::json!([0, 0, 0, 0, 0]);
        let directory = tempdir().unwrap();
        let path = directory.path().join("round-tripped.json");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let loaded = GameSaveFile::read_from(&path)
            .expect("the automatic party is the v96 semantics even when explicit");
        assert_eq!(loaded.header.version, 96);
        assert_eq!(
            loaded.engine.sim_config().coop.team,
            [0; robin_engine::coop::MAX_PLAYERS]
        );
    }

    /// D30/RH-028: a genuine v96 capture (c64, empty-session snapshot)
    /// decodes through its migration with an all-zero offmap budget, and
    /// applying it against assets carrying the authored budget re-derives
    /// the budget so summon authorization opens again.
    #[test]
    fn genuine_v96_capture_rederives_offmap_budget_on_apply() {
        use robin_engine::level_data::RawReinforcementBudget;

        let path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/save-v96-genuine.json"
        ));
        let save = GameSaveFile::read_from(path)
            .expect("genuine v96 capture decodes through its migration");
        assert_eq!(save.header.version, 96);
        assert_eq!(save.engine.ai_global().offmap_budget.total, 0);
        assert!(save.engine.ai_global().offmap_entries.is_empty());

        let (mut restored, mut restored_assets) = fresh_engine();
        restored_assets.reinforcement_budget = Some(RawReinforcementBudget {
            total: 4,
            concurrent: 2,
            cooldown_ticks: 250,
        });
        let mut host = Host::scratch(800.0, 600.0);
        save.apply_to(&mut restored, &mut host, &restored_assets)
            .expect("migrated genuine v96 payload applies");

        let budget = &restored.ai_global().offmap_budget;
        assert_eq!(budget.total, 4);
        assert_eq!(budget.remaining, 4);
        assert_eq!(budget.live, 0);
        let mut probe = restored.ai_global().offmap_budget.clone();
        assert!(
            probe.authorize(0),
            "summon gate must open after re-derivation"
        );
    }

    /// D30/RH-028: a v96-labelled document carrying a post-v96 offmap field
    /// is mislabelled and must bail in migration rather than restore the
    /// field.
    #[test]
    fn version_96_document_with_post_v96_offmap_field_is_rejected() {
        let genuine = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/save-v96-genuine.json"
        ))
        .expect("genuine v96 fixture reads");
        let mut document: serde_json::Value =
            serde_json::from_str(&genuine).expect("genuine v96 fixture parses");
        document["engine"]["ai"]["global"]["offmap_budget"] = serde_json::json!({
            "total": 9, "concurrent": 1, "cooldown_ticks": 10,
            "remaining": 9, "live": 0, "next_allowed_frame": 0
        });
        let directory = tempdir().unwrap();
        let path = directory.path().join("mislabelled-offmap.json");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let error = GameSaveFile::read_from(&path)
            .expect_err("a v96-labelled document carrying offmap_budget is rejected");
        assert!(
            format!("{error:#}").contains("post-v96 field at /engine/ai/global/offmap_budget"),
            "{error:#}"
        );
    }

    #[test]
    fn version_97_without_post_97_optional_fields_keeps_their_defaults() {
        use robin_engine::campaign::{Campaign, PcDescription};
        use robin_engine::engine::{Engine, LevelAssets};
        use robin_engine::pc_status::{PcStatus, Perk, SkillName};
        use robin_engine::player_profile::DifficultyLevel;
        use robin_engine::profiles::{CharacterProfile, CharacterProfileIdx};

        // A character carrying progression, ammo and every purchased perk: the
        // perk fields are newer than the save version under test, so the load
        // must default them while keeping everything that existed before.
        let mut status =
            PcStatus::from_profile(&CharacterProfile::default(), true, DifficultyLevel::Medium);
        status.human_status.add_experience(SkillName::Bow, 250);
        status.num_arrows = 9;
        status.grant_perk(Perk::KeepMovingInCombat);
        status.grant_perk(Perk::AutoLoot);
        status.grant_perk(Perk::NoFriendlyFireDamage);
        status.grant_perk(Perk::NoFriendlyFireKnockback);
        let mut campaign = Campaign::default();
        campaign.characters.push(PcDescription {
            character_profile_idx: Some(CharacterProfileIdx(0)),
            instanced: true,
            status: status.clone(),
            skills: Default::default(),
        });
        let mut assets = LevelAssets::new();
        let mut engine = Engine::new_for_test(800.0, 600.0, campaign, &mut assets)
            .expect("construct scriptless test engine");
        assert_eq!(
            engine.campaign().characters.len(),
            1,
            "engine construction must keep the seeded campaign character"
        );
        engine.test_set_frame_counter(12345);
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "Existing campaign".into());
        let mut document = serde_json::to_value(save).unwrap();
        fn remove_additions(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.remove("prevent_victory_in_combat");
                    map.remove("cooperative_campaign");
                    // The cooperative-pause aggregate postdates version 97;
                    // its fields must load through `#[serde(default)]`.
                    map.remove("coop_pause_active");
                    map.remove("coop_pause_frame");
                    map.remove("coop_pause_decision_id");
                    // Off-map reinforcement bookkeeping postdates version 97
                    // as well; an old save has neither field.
                    map.remove("offmap_entries");
                    map.remove("offmap_budget");
                    // The purchased-perk fields did not exist in the versions
                    // below; they must load through `#[serde(default)]`.
                    map.remove("keep_moving_in_combat");
                    map.remove("auto_loot");
                    map.remove("no_friendly_fire_damage");
                    map.remove("no_friendly_fire_knockback");
                    if let Some(coop) = map.get_mut("coop").and_then(|v| v.as_object_mut()) {
                        coop.remove("campaign");
                        coop.remove("team");
                    }
                    for child in map.values_mut() {
                        remove_additions(child);
                    }
                }
                serde_json::Value::Array(values) => {
                    for child in values {
                        remove_additions(child);
                    }
                }
                _ => {}
            }
        }
        remove_additions(&mut document);
        let directory = tempdir().unwrap();
        let path = directory.path().join("existing.json");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let loaded = GameSaveFile::read_from(&path).unwrap();
        assert_eq!(loaded.header.version, 97);
        assert_eq!(loaded.engine.sim_config().coop.team, [0; 5]);
        assert_eq!(loaded.engine.frame_counter(), 12345);
        assert!(!loaded.engine.sim_config().coop.campaign);
        assert!(loaded.engine.sim_config().prevent_victory_in_combat);
        assert_eq!(loaded.header.cooperative_campaign, None);
        assert_eq!(
            loaded.engine.campaign().characters[0].status,
            PcStatus {
                keep_moving_in_combat: false,
                auto_loot: false,
                no_friendly_fire_damage: false,
                no_friendly_fire_knockback: false,
                ..status.clone()
            },
            "a save written before the perk fields existed keeps its \
             progression and ammo and loads every perk as unowned"
        );
    }

    #[test]
    #[ignore = "requires ROBIN_SAVE_COMPAT_FIXTURE pointing to an existing version-97 save"]
    fn existing_version_97_save_loads() {
        let path = std::env::var("ROBIN_SAVE_COMPAT_FIXTURE").unwrap();
        let save = GameSaveFile::read_from(Path::new(&path)).unwrap();
        assert_eq!(save.header.version, 97);
        let campaign_before = serde_json::to_value(save.engine.campaign()).unwrap();
        let cooperative = save
            .engine
            .clone()
            .for_cooperative_campaign_resume(robin_engine::coop::CoopRules {
                campaign: true,
                players: 2,
                ..Default::default()
            })
            .unwrap();
        assert!(cooperative.sim_config().coop.campaign);
        assert_eq!(
            serde_json::to_value(cooperative.campaign()).unwrap(),
            campaign_before
        );
        let encoded = serde_json::to_string(&save).unwrap();
        let restored: GameSaveFile = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            robin_engine::replay::state_hash(&save.engine),
            robin_engine::replay::state_hash(&restored.engine)
        );
    }

    #[test]
    fn save_round_trip_via_json() {
        // Seed scalar engine fields via `test_set_*` helpers (the only
        // back door into `EngineInner` from outside robin_engine), then
        // capture → JSON → decode → apply, and check the fields survived.
        let (mut engine, _assets) = fresh_engine();
        engine.test_set_frame_counter(12345);
        engine.test_set_mission_flags(false, false, true);
        let host = Host::scratch(800.0, 600.0);

        let save = GameSaveFile::capture(&engine, &host, 7, "Test Save".into());

        let json = serde_json::to_string(&save).expect("serialize");
        let decoded: GameSaveFile = serde_json::from_str(&json).expect("deserialize");
        decoded.header.validate().unwrap();
        assert_eq!(decoded.header.mission_id, 7);
        assert_eq!(decoded.header.display_text, "Test Save");

        let (mut engine2, assets2) = fresh_engine();
        let mut host2 = Host::scratch(800.0, 600.0);
        decoded
            .apply_to(&mut engine2, &mut host2, &assets2)
            .expect("apply decoded save");
        engine2.test_assert_level_assets_attached(&assets2);
        assert_eq!(engine2.frame_counter(), 12345);
        assert!(engine2.mission().mission_won);
    }

    #[test]
    fn full_save_restores_initialized_and_populated_achievement_trackers() {
        let (mut engine, assets) = fresh_engine();
        engine.test_seed_achievement_persistence(&assets);
        engine.test_set_frame_counter(42);
        let host = Host::scratch(800.0, 600.0);
        let expected = engine.mission_achievement_state().clone();
        let expected_native = bitcode::encode(&expected);
        let expected_hash = robin_util::state_hash::compute(&expected);
        let document = serde_json::to_value(&expected).unwrap();
        for field in [
            "npc_baselines",
            "party_health",
            "wasp_targets",
            "pending_stings",
            "qa_actors",
            "qa_successes",
        ] {
            assert!(
                !document[field].as_object().expect(field).is_empty(),
                "{field} fixture must be populated"
            );
        }
        assert!(
            !document["qa_successes"]["1"]
                .as_object()
                .unwrap()
                .is_empty()
        );

        let save = GameSaveFile::capture(&engine, &host, 7, "Populated achievement save".into());
        let identity = save.replay_identity().unwrap();
        let encoded = serde_json::to_vec(&save).expect("serialize populated full save");
        let decoded: GameSaveFile =
            serde_json::from_slice(&encoded).expect("decode populated full save");
        assert_eq!(decoded.replay_identity().unwrap(), identity);
        assert_eq!(decoded.engine.mission_achievement_state(), &expected);

        let (mut restored, restored_assets) = fresh_engine();
        let mut restored_host = Host::scratch(800.0, 600.0);
        decoded
            .apply_to(&mut restored, &mut restored_host, &restored_assets)
            .expect("restore populated full save");
        assert_eq!(restored.frame_counter(), 42);
        let actual = restored.mission_achievement_state();
        assert_eq!(actual, &expected);
        assert_eq!(bitcode::encode(actual), expected_native);
        assert_eq!(robin_util::state_hash::compute(actual), expected_hash);
        let recaptured = GameSaveFile::capture(&restored, &restored_host, 7, "Restored".into());
        let second: GameSaveFile =
            serde_json::from_slice(&serde_json::to_vec(&recaptured).unwrap()).unwrap();
        assert_eq!(second.engine.mission_achievement_state(), &expected);
    }

    #[test]
    fn replay_save_projection_matches_disk_and_preserves_live_ai_state() {
        let (mut engine, mut assets) = fresh_engine();
        std::sync::Arc::make_mut(&mut assets.profile_manager)
            .soldiers
            .push(robin_engine::profiles::SoldierProfile::default());
        let mut ai = robin_engine::ai_enemy::EnemyAi::new(0);
        ai.base.blood_alcohol = 23;
        ai.base.frame_when_enemy_detected = 41;
        let owner = engine.test_add_entity(robin_engine::element::Entity::Soldier(
            robin_engine::element::ActorSoldier {
                element: {
                    let mut initial_element = robin_engine::element::ElementData::default();
                    initial_element.kind = robin_engine::element::ElementKind::ActorSoldier;
                    initial_element
                },
                actor: Default::default(),
                human: Default::default(),
                npc: {
                    robin_engine::element::NpcData {
                        ai: robin_engine::element::AiActorData {
                            ai_brain: robin_engine::element::AiBrain::Enemy(Box::new(ai)),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                },
                soldier: robin_engine::element::SoldierData {
                    cached_camp: robin_engine::element_kinds::Camp::Lacklandists,
                    ..Default::default()
                },
            },
        ));
        let live_ai_state = |engine: &Engine| {
            let ai = engine
                .get_entity(owner)
                .unwrap()
                .npc_data()
                .unwrap()
                .ai_brain
                .base()
                .unwrap();
            (ai.blood_alcohol, ai.frame_when_enemy_detected)
        };
        let host = Host::scratch(800.0, 600.0);
        let game = crate::game::Game::default();
        let pinned =
            GameRuntimeSnapshot::capture(&engine, &host, &game).expect("canonical replay save");
        assert_eq!(
            pinned.replay_identity().unwrap(),
            GameRuntimeSnapshot::identity_of_live(&engine, &host, &game).unwrap()
        );
        let pinned_engine = Engine::from_persisted_state(pinned.engine.clone());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("QuickSave.json");
        GameSaveFile::capture(&engine, &host, 7, "live AI state".into())
            .write_to(&path)
            .expect("write live save");
        let disk = GameSaveFile::read_from(&path).expect("read live save");
        assert_eq!(live_ai_state(&engine), (23, 41), "capture is read-only");
        assert_eq!(live_ai_state(&disk.engine), (23, 41));
        assert_eq!(live_ai_state(&pinned_engine), live_ai_state(&disk.engine));
        let mut replay_engine = engine.clone();
        let mut replay_host = Host::scratch(800.0, 600.0);
        let mut replay_game = crate::game::Game::default();
        pinned
            .apply_to_with_game(
                &mut replay_engine,
                &mut replay_host,
                &mut replay_game,
                &assets,
            )
            .expect("restore replay save");
        let mut live_host = host;
        let mut live_game = game;
        disk.apply_to_with_game(&mut engine, &mut live_host, &mut live_game, &assets)
            .expect("restore live save");
        assert_eq!(
            robin_engine::replay::state_hash(&replay_engine),
            robin_engine::replay::state_hash(&engine)
        );
        assert_eq!(live_ai_state(&replay_engine), live_ai_state(&engine));
    }

    #[test]
    fn populated_sequence_insertion_order_survives_disk_and_replay_save_projection() {
        use robin_engine::sequence::{Sequence, SequenceElement};
        let (mut engine, _) = fresh_engine();
        // Numeric launch order crosses the lexical 1,10,11,...,2 boundary.
        // An intermediate JSON Value silently sorts the serialized map keys.
        for _ in 0..12 {
            let mut sequence = Sequence::new();
            sequence.append_element(SequenceElement::new_generic(
                1,
                robin_engine::element::Command::WaitTimer,
                None,
            ));
            engine.test_launch_sequence(sequence);
        }
        let host = Host::scratch(800.0, 600.0);
        let game = crate::game::Game::default();
        let expected_hash = robin_engine::replay::state_hash(&engine);
        let save = GameSaveFile::capture(&engine, &host, 7, "sequence order".into());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("QuickSave.json");
        save.write_to(&path).expect("write ordered sequence save");
        let sealed = fs::read(&path).unwrap();
        let envelope: SaveEnvelope<'_> = serde_json::from_slice(&sealed).unwrap();
        let document: serde_json::Value = serde_json::from_str(envelope.payload.get()).unwrap();
        let legacy: GameSaveFile = serde_json::from_value(document).unwrap();
        assert_ne!(
            robin_engine::replay::state_hash(&legacy.engine),
            expected_hash,
            "fixture must expose the prior Value decoder's sequence-order loss"
        );
        let disk = GameSaveFile::read_from(&path).expect("read ordered sequence save");
        assert_eq!(
            robin_engine::replay::state_hash(&disk.engine),
            expected_hash,
            "disk load must retain persisted sequence insertion order"
        );
        let pinned =
            GameRuntimeSnapshot::capture(&engine, &host, &game).expect("pin ordered sequence save");
        let pinned_engine = Engine::from_persisted_state(pinned.engine);
        assert_eq!(
            robin_engine::replay::state_hash(&pinned_engine),
            expected_hash,
            "replay projection must retain persisted sequence insertion order"
        );
        assert_eq!(
            disk.engine.parity_sequence_manager_state(),
            engine.parity_sequence_manager_state()
        );
        assert_eq!(
            pinned_engine.parity_sequence_manager_state(),
            engine.parity_sequence_manager_state()
        );
    }

    #[test]
    fn full_save_round_trips_populated_diplomacy_and_mission_asset_state() {
        use robin_engine::diplomacy::{DiplomacyDefinition, DiplomacyRule, Relationship};
        use robin_engine::element::Camp;

        let (mut engine, _assets) = fresh_engine();
        engine.test_set_diplomacy(
            true,
            false,
            DiplomacyDefinition {
                player_coalition: vec![Camp::ROYALIST_ID, 4],
                relationships: vec![DiplomacyRule {
                    first: 2,
                    second: 7,
                    relationship: Relationship::Neutral,
                }],
            },
        );
        let host = Host::scratch(1280.0, 720.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "Diplomacy autosave".into());

        let encoded = serde_json::to_string_pretty(&save).expect("serialize realistic full save");
        let document: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            document["engine"]["mission_domain"]["diplomacy"]["relationships"],
            serde_json::json!([
                {"first": 0, "second": 4, "relationship": "allied"},
                {"first": 2, "second": 7, "relationship": "neutral"}
            ])
        );
        assert_eq!(
            document["header"]["mission_assets"]["mission_basename"],
            "TestMission7"
        );

        let decoded: GameSaveFile =
            serde_json::from_str(&encoded).expect("deserialize realistic full save");
        assert!(
            decoded
                .engine
                .camps_are_allied(Camp::Royalists, Camp::Custom(4))
        );
        assert_eq!(
            decoded
                .engine
                .relationship(Camp::Custom(7), Camp::Custom(2)),
            Relationship::Neutral
        );
        assert_eq!(decoded.header.mission_assets, save.header.mission_assets);
        assert_eq!(
            decoded.replay_identity().unwrap(),
            save.replay_identity().unwrap()
        );
    }

    #[test]
    fn save_apply_preserves_populated_canonical_script_globals_and_zero_holes() {
        let (engine, _) = fresh_engine();
        // This intentionally populated serialization input tests client save
        // persistence. Real SCB/native global writes are covered in the engine.
        let mut expected = vec![0; 16];
        expected[0] = 7;
        expected[15] = 9;
        let mut fixture = serde_json::to_value(&engine).unwrap();
        fixture["scripts"]["globals"] = serde_json::json!(expected);
        let engine: Engine = serde_json::from_value(fixture).unwrap();
        assert_eq!(engine.script_globals(), expected);

        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "canonical globals".into());
        assert_eq!(save.engine.script_globals(), expected);
        let bytes = serde_json::to_vec(&save).unwrap();
        let decoded: GameSaveFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.engine.script_globals(), expected);

        let (mut restored, assets) = fresh_engine();
        let mut restored_host = Host::scratch(800.0, 600.0);
        decoded
            .apply_to(&mut restored, &mut restored_host, &assets)
            .expect("apply populated canonical-global save");
        assert_eq!(restored.script_globals(), expected);
    }

    #[test]
    fn save_apply_round_trips_live_ai_slot_zero_without_null_collapse() {
        let (mut engine, mut assets) = fresh_engine();
        std::sync::Arc::make_mut(&mut assets.profile_manager)
            .soldiers
            .push(robin_engine::profiles::SoldierProfile::default());
        let mut ai = robin_engine::ai_enemy::EnemyAi::new(0);
        ai.base.primary_target = Some(robin_engine::ai::AiEntityHandle::new(0));
        let owner = engine.test_add_entity(robin_engine::element::Entity::Soldier(
            robin_engine::element::ActorSoldier {
                element: {
                    let mut initial_element = robin_engine::element::ElementData::default();
                    initial_element.kind = robin_engine::element::ElementKind::ActorSoldier;
                    initial_element
                },
                actor: Default::default(),
                human: Default::default(),
                npc: {
                    robin_engine::element::NpcData {
                        ai: robin_engine::element::AiActorData {
                            ai_brain: robin_engine::element::AiBrain::Enemy(Box::new(ai)),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                },
                soldier: robin_engine::element::SoldierData {
                    cached_camp: robin_engine::element_kinds::Camp::Lacklandists,
                    ..Default::default()
                },
            },
        ));
        assert_eq!(owner.index(), 0, "fixture must occupy live arena slot zero");
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "typed slot zero".into());

        let json = serde_json::to_string(&save).expect("serialize current save schema");
        assert!(json.contains(r#""primary_target":{"entity":0}"#));
        let decoded: GameSaveFile =
            serde_json::from_str(&json).expect("decode current save schema");
        assert_eq!(
            decoded.engine.parity_entity_runtime_state(owner, &assets)["npc_ai"]["targets"]["primary"],
            serde_json::json!({"kind": "soldier", "index": 0})
        );

        let (mut restored, _) = fresh_engine();
        let restored_assets = assets;
        let mut restored_host = Host::scratch(800.0, 600.0);
        decoded
            .apply_to(&mut restored, &mut restored_host, &restored_assets)
            .expect("apply typed slot-zero save");
        assert_eq!(
            restored.parity_entity_runtime_state(owner, &restored_assets)["npc_ai"]["targets"]["primary"],
            serde_json::json!({"kind": "soldier", "index": 0})
        );
    }

    #[test]
    fn save_payload_round_trips_required_camera_transition_inputs() {
        let (mut engine, _assets) = fresh_engine();
        let expected = (
            true,
            true,
            robin_engine::coordinates::MapVec::new(3.0, -4.0),
            7,
            Some(robin_engine::coordinates::ScreenPoint::new(123.0, 456.0)),
        );
        engine.test_set_camera_transition_inputs(
            expected.0, expected.1, expected.2, expected.3, expected.4,
        );
        let host = Host::scratch(800.0, 600.0);

        let save = GameSaveFile::capture(&engine, &host, 7, "camera inputs".into());
        let json = serde_json::to_string(&save).expect("serialize current save");
        let decoded: GameSaveFile = serde_json::from_str(&json).expect("decode current save");

        assert_eq!(decoded.engine.test_camera_transition_inputs(), expected);
    }

    #[test]
    fn save_requires_game_persistent_state() {
        let (engine, _assets) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "required".into());
        let mut value = serde_json::to_value(save).unwrap();
        value.as_object_mut().unwrap().remove("game_persistent");

        assert!(serde_json::from_value::<GameSaveFile>(value).is_err());
    }

    #[test]
    fn current_v52_requires_every_persistent_game_flag() {
        let (engine, _assets) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let required_fields = [
            "campaign_map_active",
            "campaign_map_displayed",
            "men_to_blazon_conversion",
            "start_mission_enabled",
            "quit_mission_enabled",
            "start_mission_disabled_temp",
            "quit_mission_disabled_temp",
            "draw_hidden",
        ];

        for field in required_fields {
            let save = GameSaveFile::capture(&engine, &host, 7, "required".into());
            let mut value = serde_json::to_value(save).unwrap();
            value["game_persistent"]
                .as_object_mut()
                .expect("serialized persistent game state")
                .remove(field);
            assert!(
                serde_json::from_value::<GameSaveFile>(value).is_err(),
                "current v52 payload missing {field} must be rejected"
            );
        }
    }

    #[test]
    fn direct_launch_save_retains_exact_construction_and_restart_checkpoint() {
        use robin_engine::campaign::Campaign;
        use robin_engine::engine::SimConfig;
        use robin_engine::player_profile::DifficultyLevel;

        let construction_config = SimConfig {
            difficulty: DifficultyLevel::Hard,
            amount_of_speaking: 9,
            golden_eye: true,
            // This synthetic level deliberately has no mission program.
            script_enabled: false,
            ..Default::default()
        };

        let campaign = crate::game_session::establish_mission_restart_boundary(
            Campaign::default(),
            0x3333_4444,
            construction_config,
        );
        let mut assets = engine_api::LevelAssets::new();
        let engine = Engine::new_for_test_with_simulation(
            800.0,
            600.0,
            campaign,
            &mut assets,
            0x3333_4444,
            construction_config,
        )
        .unwrap();
        let host = Host::scratch(800.0, 600.0);
        let encoded = serde_json::to_string(&GameSaveFile::capture(
            &engine,
            &host,
            0,
            "checkpoint".into(),
        ))
        .unwrap();
        let loaded: GameSaveFile = serde_json::from_str(&encoded).unwrap();

        assert_eq!(
            loaded.engine.mission_start_simulation(),
            (0x3333_4444, construction_config)
        );
        assert_eq!(
            loaded.engine.campaign().restart_simulation_checkpoint(),
            (0x3333_4444, construction_config)
        );
        assert!(loaded.engine.campaign().pre_mission_was_preselected);
        let mut restarted_campaign = loaded.engine.campaign().clone();
        assert!(restarted_campaign.restore_snapshot());
        assert_eq!(
            restarted_campaign.restart_simulation_checkpoint(),
            (0x3333_4444, construction_config)
        );
    }

    #[test]
    fn write_and_read_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_save.json");

        let (mut engine, _assets) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        engine.test_set_frame_counter(999);
        let save = GameSaveFile::capture(&engine, &host, 1, "Disk Save".into());
        save.write_to(&path).unwrap();

        let loaded = GameSaveFile::read_from(&path).unwrap();
        assert_eq!(loaded.header.mission_id, 1);
        assert_eq!(loaded.engine.frame_counter(), 999);
    }

    #[test]
    fn write_refuses_non_current_version() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let mut save = GameSaveFile::capture(&engine, &host, 7, "stale version".into());
        save.header.version = 96;
        let directory = tempdir().unwrap();
        let path = directory.path().join("stale.json");
        let error = save.write_to(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("save payload is not the current schema"),
            "{error:#}"
        );
        assert!(!path.exists(), "a refused write must not create the file");
    }

    #[test]
    fn oversized_save_file_is_rejected_before_its_bytes_are_read() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("oversized.json");
        let file = fs::File::create(&path).unwrap();
        file.set_len(SAVE_DOCUMENT_BYTES as u64 + 1).unwrap();
        drop(file);
        let error = GameSaveFile::read_from(&path).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::TooLarge {
                artifact: "save file",
                limit: SAVE_DOCUMENT_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn oversized_save_bytes_are_rejected_before_decoding() {
        let error = GameSaveFile::decode_bytes(&vec![b' '; SAVE_DOCUMENT_BYTES + 1]).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::TooLarge { .. })
        ));
    }

    #[test]
    fn save_envelope_round_trips_the_exact_payload() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "envelope".into());
        let sealed = save.encode_storage().unwrap();
        let envelope: SaveEnvelope<'_> = serde_json::from_slice(&sealed).unwrap();
        assert_eq!(envelope.version, SAVE_ENVELOPE_VERSION);
        assert_eq!(
            envelope.sha256,
            hex::encode(Sha256::digest(envelope.payload.get().as_bytes()))
        );
        let decoded =
            GameSaveFile::decode_persisted(std::str::from_utf8(&sealed).unwrap()).unwrap();
        assert_eq!(
            decoded.replay_identity().unwrap(),
            save.replay_identity().unwrap()
        );
        // The browser transport carries the same sealed envelope.
        // `open_browser_blob` returns the transport value verbatim: the JSON
        // string literal `encode_browser_blob` produced for the sealed text.
        // Unwrapping that one layer must recover the native sealed bytes.
        let encoded = crate::savegame::autosave_store::encode_browser_save(&save).unwrap();
        let opened = crate::savegame::autosave_store::open_browser_blob(
            &encoded,
            crate::persistence_input::BlobLimits::SAVE,
        )
        .unwrap();
        let carried_sealed: String = serde_json::from_str(&opened).unwrap();
        assert_eq!(carried_sealed.as_bytes(), sealed.as_slice());
        let decoded = crate::savegame::autosave_store::decode_browser_save(&encoded).unwrap();
        assert_eq!(
            decoded.replay_identity().unwrap(),
            save.replay_identity().unwrap()
        );
    }

    #[test]
    fn save_envelope_rejects_a_tampered_payload() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "tampered".into());
        let payload = serde_json::to_string(&save).unwrap();
        let sha256 = hex::encode(Sha256::digest(payload.as_bytes()));
        let tampered = payload.replacen("\"mission_id\":7", "\"mission_id\":8", 1);
        assert_ne!(tampered, payload, "the fixture must contain the header id");
        let envelope = serde_json::json!({
            "version": SAVE_ENVELOPE_VERSION,
            "sha256": sha256,
            "payload": serde_json::from_str::<serde_json::Value>(&tampered).unwrap(),
        });
        let error = GameSaveFile::decode_persisted(&envelope.to_string()).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn save_envelope_rejects_an_unknown_field() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "unknown envelope".into());
        let sealed = save.encode_storage().unwrap();
        let mut document: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
        document["extra"] = 1.into();
        let error = GameSaveFile::decode_persisted(&document.to_string()).unwrap_err();
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
    }

    #[test]
    fn save_envelope_rejects_an_unsupported_version() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "future envelope".into());
        let sealed = save.encode_storage().unwrap();
        let mut document: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
        document["version"] = (SAVE_ENVELOPE_VERSION + 1).into();
        let error = GameSaveFile::decode_persisted(&document.to_string()).unwrap_err();
        let error = error.downcast::<PersistenceInputError>().unwrap();
        assert!(matches!(
            error,
            PersistenceInputError::UnsupportedEnvelopeVersion {
                version,
                expected: SAVE_ENVELOPE_VERSION,
                ..
            } if version == SAVE_ENVELOPE_VERSION + 1
        ));
    }

    #[test]
    fn sealed_payload_header_reads_back_via_read_from_payload() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "sealed header".into());
        let directory = tempdir().unwrap();
        let path = directory.path().join("sealed.json");
        // The production write path seals the payload in the storage envelope.
        save.write_to(&path).unwrap();

        // Regression pin: a sealed slot file must yield its header on an
        // index rebuild, not be skipped as a headerless document.
        let header = SaveHeader::read_from_payload(&path).unwrap();
        assert_eq!(header.magic, save.header.magic);
        assert_eq!(header.version, save.header.version);
        assert_eq!(header.mission_id, save.header.mission_id);

        // Flipping a payload byte without re-sealing fails the envelope
        // checksum before any header is adopted.
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        document["payload"]["header"]["mission_id"] = 8.into();
        fs::write(&path, document.to_string()).unwrap();
        let error = SaveHeader::read_from_payload(&path).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn unwrapped_save_document_still_decodes() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "bare".into());
        let directory = tempdir().unwrap();
        let path = directory.path().join("bare.json");
        fs::write(&path, serde_json::to_vec(&save).unwrap()).unwrap();
        let loaded = GameSaveFile::read_from(&path).unwrap();
        assert_eq!(
            loaded.replay_identity().unwrap(),
            save.replay_identity().unwrap()
        );
    }

    #[test]
    fn header_preflight_borrows_the_header_from_the_input() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "preflight".into());
        let json = serde_json::to_string(&save).unwrap();
        let header = super::probe_header(&json).unwrap();
        let start = json.as_bytes().as_ptr() as usize;
        let end = start + json.len();
        let pointer = header.get().as_ptr() as usize;
        assert!(
            pointer >= start && pointer < end,
            "the probe must borrow the header, not copy it"
        );

        let document = serde_json::json!({
            "header": serde_json::to_value(&save.header).unwrap(),
            "engine": {},
        })
        .to_string();
        assert!(super::probe_header(&document).is_ok());
        assert!(
            GameSaveFile::decode_persisted(&document).is_err(),
            "the full decode still validates the payload"
        );
    }

    #[test]
    fn header_preflight_does_not_validate_the_payload() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&engine, &host, 7, "trailing".into());
        let trailing = format!("{}x", serde_json::to_string(&save).unwrap());
        assert!(super::probe_header(&trailing).is_ok());
        let directory = tempdir().unwrap();
        let path = directory.path().join("trailing.json");
        fs::write(&path, &trailing).unwrap();
        assert!(GameSaveFile::read_from(&path).is_err());
    }

    #[test]
    fn unknown_payload_field_is_rejected() {
        let (engine, _) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);
        let document =
            serde_json::to_value(GameSaveFile::capture(&engine, &host, 7, "unknown".into()))
                .unwrap();
        let directory = tempdir().unwrap();
        let path = directory.path().join("unknown.json");
        for (pointer, expected_path) in [
            ("", "bogus_field"),
            ("/engine", "engine.bogus_field"),
            ("/engine/control", "engine.control.bogus_field"),
            (
                "/engine/control/sim_config/coop",
                "engine.control.sim_config.coop.bogus_field",
            ),
            (
                "/engine/mission_domain/campaign",
                "engine.mission_domain.campaign.bogus_field",
            ),
            ("/sound", "sound.bogus_field"),
            ("/game_persistent", "game_persistent.bogus_field"),
        ] {
            let mut injected = document.clone();
            let target = if pointer.is_empty() {
                &mut injected
            } else {
                injected.pointer_mut(pointer).expect(pointer)
            };
            target
                .as_object_mut()
                .expect(pointer)
                .insert("bogus_field".into(), true.into());
            fs::write(&path, serde_json::to_vec(&injected).unwrap()).unwrap();
            let error = GameSaveFile::read_from(&path)
                .expect_err("an unknown payload field must be rejected");
            let message = format!("{error:#}");
            assert!(message.contains("unknown field"), "{pointer}: {message}");
            assert!(message.contains(expected_path), "{pointer}: {message}");
        }
    }

    #[test]
    fn read_rejects_future_save_version_before_deserializing_engine() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("future_save.json");
        for version in [98, 99, 100] {
            let future = serde_json::json!({
                "header": { "magic": SAVE_MAGIC, "version": version },
                "engine": {},
            });
            fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
            let error = GameSaveFile::read_from(&path)
                .expect_err("a save newer than this build is rejected");
            assert_eq!(
                format!("{error:#}"),
                format!(
                    "unsupported save file version: expected {SAVE_FORMAT_VERSION}, got {version} (save is newer than this build)"
                )
            );
        }
    }

    // Every retired schema must fail at the header: the engine payload is
    // intentionally incomplete and must never reach the current decoder.
    #[rstest::rstest]
    #[case::v46_previous_script_effects_payload(46, true)]
    #[case::v59_previous_rust_achievement_schema(59, true)]
    #[case::v75_pre_fifo_schema(75, false)]
    #[case::v76_pre_canonical_script_globals(76, false)]
    #[case::v77_duplicate_post_initialize_and_stale_messenger(77, false)]
    #[case::v78_unused_sound_and_ai_claim_layout(78, false)]
    #[case::v79_obsolete_recorder_wrapper(79, false)]
    #[case::v80_unused_location_and_object_fields(80, false)]
    #[case::v81_duplicate_soldier_presence_flags(81, false)]
    #[case::v82_deferred_ai_state(82, false)]
    fn read_rejects_retired_schema_before_deserializing_engine(
        #[case] version: u32,
        #[case] full_header: bool,
    ) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old_save.json");
        let mut header = serde_json::json!({ "magic": SAVE_MAGIC, "version": version });
        if full_header {
            header["mission_id"] = 1.into();
            header["timestamp_unix"] = 0.into();
            header["display_text"] = "Old Save".into();
        }
        let old_save = serde_json::json!({ "header": header, "engine": {} });
        fs::write(&path, serde_json::to_vec(&old_save).unwrap()).unwrap();

        let error = GameSaveFile::read_from(&path)
            .expect_err("retired save schemas must be rejected at the header");
        assert_eq!(
            format!("{error:#}"),
            format!("unsupported save file version: expected {SAVE_FORMAT_VERSION}, got {version}")
        );
    }

    #[test]
    fn profile_save_subdirectory_formats_with_zero_padding() {
        assert_eq!(profile_save_subdirectory(0), "Profile_000");
        assert_eq!(profile_save_subdirectory(7), "Profile_007");
        assert_eq!(profile_save_subdirectory(99), "Profile_099");
        assert_eq!(profile_save_subdirectory(1000), "Profile_1000");
    }

    #[test]
    fn default_save_directory_respects_env_override() {
        // `ROBINHOOD_SAVE_DIR` is process-global; every test that touches it
        // shares the resolver's lock.
        let _guard = crate::install_home::ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dir = tempdir().unwrap();
        // Safety: the set_var call is serialized by ENV_LOCK.
        unsafe { std::env::set_var("ROBINHOOD_SAVE_DIR", dir.path()) };
        let resolved = default_save_directory();
        assert_eq!(resolved.as_deref(), Some(dir.path()));
        unsafe { std::env::remove_var("ROBINHOOD_SAVE_DIR") };
    }

    #[test]
    fn thumbnail_rgb_and_rgba_decoding_share_colors_and_ignore_alpha() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("channels.png");
        let source = [
            [255, 0, 0, 0],
            [0, 255, 0, 50],
            [0, 0, 255, 128],
            [123, 45, 67, 255],
        ];
        let expected: Vec<_> = source
            .iter()
            .map(|p| robin_util::color::rgb565(p[0], p[1], p[2]))
            .collect();
        for (color, channels) in [(png::ColorType::Rgb, 3), (png::ColorType::Rgba, 4)] {
            let pixels: Vec<u8> = source
                .iter()
                .flat_map(|pixel| pixel[..channels].iter().copied())
                .collect();
            let mut encoded = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut encoded, 2, 2);
                encoder.set_color(color);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().unwrap();
                writer.write_image_data(&pixels).unwrap();
                writer.finish().unwrap();
            }
            fs::write(&path, encoded).unwrap();
            let thumbnail = Thumbnail::read_from(&path).unwrap();
            assert_eq!((thumbnail.width, thumbnail.height), (2, 2));
            assert_eq!(thumbnail.pixels, expected);
        }
    }

    #[test]
    fn thumbnail_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("thumb.png");
        let pixels: Vec<u16> = (0..(THUMB_WIDTH as u32 * THUMB_HEIGHT as u32))
            .map(|i| (i & 0xFFFF) as u16)
            .collect();
        let thumb = Thumbnail::from_pixels(THUMB_WIDTH, THUMB_HEIGHT, pixels.clone()).unwrap();
        thumb.write_to(&path).unwrap();
        let loaded = Thumbnail::read_from(&path).unwrap();
        assert_eq!(loaded.width, THUMB_WIDTH);
        assert_eq!(loaded.height, THUMB_HEIGHT);
        assert_eq!(loaded.pixels, pixels);
    }

    #[test]
    fn optional_thumbnail_distinguishes_missing_corrupt_and_valid_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("preview.png");
        assert!(Thumbnail::read_optional_from(&path).unwrap().is_none());
        fs::write(&path, b"not a png").unwrap();
        assert!(Thumbnail::read_optional_from(&path).is_err());
        let thumbnail = Thumbnail::from_pixels(1, 1, vec![0]).unwrap();
        thumbnail.write_to(&path).unwrap();
        let encoded = fs::read(&path).unwrap();
        fs::write(&path, &encoded[..encoded.len() / 2]).unwrap();
        assert!(Thumbnail::read_optional_from(&path).is_err());
        thumbnail.write_to(&path).unwrap();
        assert_eq!(
            Thumbnail::read_optional_from(&path)
                .unwrap()
                .unwrap()
                .pixels,
            vec![0]
        );
        assert!(Thumbnail::read_optional_from(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn optional_thumbnail_preserves_filesystem_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("loop.png");
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(Thumbnail::read_optional_from(&path).is_err());
    }

    #[test]
    fn thumbnail_rejects_invalid_png() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bad_thumb.png");
        fs::write(&path, b"not a png").unwrap();
        assert!(Thumbnail::read_from(&path).is_err());
    }

    #[test]
    fn thumbnail_rejects_unsupported_headers_before_decoding_pixels() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("unsupported.png");
        for (width, height, color, depth, expected) in [
            (
                65_536,
                1,
                png::ColorType::Rgb,
                png::BitDepth::Eight,
                "width exceeds u16",
            ),
            (
                1,
                65_536,
                png::ColorType::Rgb,
                png::BitDepth::Eight,
                "height exceeds u16",
            ),
            (
                1,
                1,
                png::ColorType::Rgb,
                png::BitDepth::Sixteen,
                "unsupported thumbnail PNG bit depth",
            ),
            (
                1,
                1,
                png::ColorType::Grayscale,
                png::BitDepth::Eight,
                "unsupported thumbnail PNG color type",
            ),
        ] {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            let mut writer = encoder.write_header().unwrap();
            // An empty IDAT gets the decoder to its pixel boundary without a
            // valid image body. Header validation must win over decode failure.
            writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
            drop(writer);
            fs::write(&path, bytes).unwrap();
            let error = Thumbnail::read_from(&path).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn thumbnail_with_absurd_dimensions_is_rejected_before_sizing_its_buffer() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("absurd.png");
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 65_535, 65_535);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        // An empty IDAT gets the decoder to its pixel boundary without a valid
        // image body; the dimension budget must win over decode failure.
        writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
        drop(writer);
        fs::write(&path, bytes).unwrap();
        let error = Thumbnail::read_from(&path).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<robin_assets::decode_budget::DecodeBudgetError>(),
                Some(robin_assets::decode_budget::DecodeBudgetError::OverLimit { .. })
            ),
            "{error:#}"
        );
    }

    #[test]
    fn thumbnail_png_file_size_is_bounded() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("huge.png");
        let file = fs::File::create(&path).unwrap();
        file.set_len(THUMBNAIL_PNG_BYTES as u64 + 1).unwrap();
        drop(file);
        let error = Thumbnail::read_from(&path).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::TooLarge {
                artifact: "thumbnail",
                ..
            })
        ));
    }

    #[test]
    fn thumbnail_layout_rejects_an_absurd_dimension() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("absurd-layout.png");
        // Serde and the public fields can bypass the checked constructor.
        let thumbnail: Thumbnail = serde_json::from_value(serde_json::json!({
            "width": 65_535, "height": 65_535, "pixels": []
        }))
        .unwrap();
        let error = thumbnail.write_to(&path).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<robin_assets::decode_budget::DecodeBudgetError>(),
            Some(robin_assets::decode_budget::DecodeBudgetError::OverLimit { .. })
        ));
        assert!(!path.exists());
    }

    #[test]
    fn thumbnail_downsampling_rejects_invalid_rgba_layouts() {
        for (width, height, pixels) in [
            (u32::MAX, u32::MAX, vec![]),
            (0, 1, vec![]),
            (1, 0, vec![]),
            (2, 2, vec![0; 15]),
            (2, 2, vec![0; 17]),
        ] {
            assert!(Thumbnail::from_rgba_downscaled(width, height, &pixels, 1, 1).is_err());
        }
        assert!(Thumbnail::from_rgba_downscaled(1, 1, &[0; 4], 0, 1).is_err());
        assert!(Thumbnail::from_rgba_downscaled(1, 1, &[0; 4], 1, 0).is_err());
    }

    #[test]
    fn thumbnail_from_pixels_length_check() {
        assert!(Thumbnail::from_pixels(0, 4, vec![]).is_none());
        assert!(Thumbnail::from_pixels(4, 0, vec![]).is_none());
        assert!(Thumbnail::from_pixels(0, 0, vec![]).is_none());
        assert!(Thumbnail::from_pixels(4, 4, vec![0; 15]).is_none());
        assert!(Thumbnail::from_pixels(4, 4, vec![0; 16]).is_some());
        assert!(Thumbnail::from_pixels(4, 4, vec![0; 17]).is_none());
    }

    #[test]
    fn invalid_thumbnail_layouts_do_not_replace_persisted_previews() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("preview.png");
        Thumbnail::from_pixels(1, 1, vec![0xffff])
            .unwrap()
            .write_to(&path)
            .unwrap();
        let original = fs::read(&path).unwrap();
        for (width, height, pixels) in [
            (0, 1, vec![]),
            (1, 0, vec![]),
            (2, 2, vec![0; 3]),
            (2, 2, vec![0; 5]),
        ] {
            // Serde and public fields can bypass the checked constructor.
            let thumbnail: Thumbnail = serde_json::from_value(serde_json::json!({
                "width": width, "height": height, "pixels": pixels
            }))
            .unwrap();
            let error = thumbnail.write_to(&path).unwrap_err();
            assert!(format!("{error:#}").contains("validating thumbnail"));
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn thumbnail_from_rgba_downscaled_samples_source_frame() {
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let thumb = Thumbnail::from_rgba_downscaled(2, 2, &rgba, 2, 2).unwrap();
        assert_eq!(thumb.width, 2);
        assert_eq!(thumb.height, 2);
        assert_eq!(thumb.pixels, vec![0xF800, 0x07E0, 0x001F, 0xFFFF]);
    }

    #[test]
    fn apply_clears_host_transient_state() {
        // Host-side post-load resync: clear input, invalidate cached
        // surfaces, reset per-frame host scratch.  Engine-side transient
        // clearing is covered by tests in the engine crate.
        let (engine, _assets) = fresh_engine();
        let host = Host::scratch(800.0, 600.0);

        let save = GameSaveFile::capture(&engine, &host, 0, String::new());

        let (mut engine3, assets3) = fresh_engine();
        let mut host2 = Host::scratch(800.0, 600.0);
        host2
            .frontend
            .input
            .start_multi_selection(Default::default());
        host2
            .frontend
            .input
            .press_left_pointer(Default::default(), 1);
        host2
            .frontend
            .apply_trajectory_preview(robin_engine::engine::input::TrajectoryPreview::HitNoArc);
        host2.frontend.input.controls.has_focus = true;
        host2.frontend.input.controls.is_alt = true;
        host2.frontend.input.gestures.portrait_action_countdown = 5;
        host2.frontend.input.feedback.mouse_shadow_color = 42;
        host2
            .frontend
            .input
            .publish_spatial_hit(robin_engine::engine::SpatialHit {
                selected_layer: 7,
                selected_patch_idx: Some(2),
                valid_position_for_move: true,
                ..Default::default()
            });

        save.apply_to(&mut engine3, &mut host2, &assets3)
            .expect("apply save");

        assert!(!host2.frontend.input.multi_selection_active());
        assert!(!host2.frontend.input.left_mouse_down());
        assert!(host2.frontend.input.feedback.focused_entity_id.is_none());
        // Snapshot restoration has always used InputState::default(), not
        // focused(): loading must not fabricate a fresh platform focus sample.
        assert!(!host2.frontend.input.controls.has_focus);
        assert!(!host2.frontend.input.controls.is_alt);
        assert_eq!(host2.frontend.input.gestures.portrait_action_countdown, 0);
        assert_eq!(host2.frontend.input.feedback.mouse_shadow_color, 0);
        assert_eq!(host2.frontend.input.spatial_hit().selected_layer, 0);
        assert!(
            host2
                .frontend
                .input
                .spatial_hit()
                .selected_patch_idx
                .is_none()
        );
        assert!(!host2.frontend.input.spatial_hit().valid_position_for_move);
        assert!(!host2.frontend.trajectory_preview().is_valid());
    }

    #[test]
    fn failed_apply_preserves_live_engine_and_host_state() {
        let (mut saved_engine, _saved_assets) = fresh_engine();
        saved_engine.test_set_frame_counter(123);
        let saved_host = Host::scratch(800.0, 600.0);
        let save = GameSaveFile::capture(&saved_engine, &saved_host, 0, String::new());

        let (mut live_engine, mut assets) = fresh_engine();
        live_engine.test_set_frame_counter(999);
        assets.entities.mobile_element_count = 1;
        let mut live_host = Host::scratch(800.0, 600.0);
        live_host
            .frontend
            .input
            .press_left_pointer(Default::default(), 1);

        let error = save
            .apply_to(&mut live_engine, &mut live_host, &assets)
            .unwrap_err();
        assert!(matches!(
            error,
            SnapshotRestoreError::WorldInvariantViolation { .. }
        ));
        assert_eq!(live_engine.frame_counter(), 999);
        assert!(live_host.frontend.input.left_mouse_down());
    }
}
