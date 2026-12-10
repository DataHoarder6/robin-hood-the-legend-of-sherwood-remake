use super::SaveGame;
use crate::save_file::{GameSaveFile, Thumbnail};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

/// Number of independently loadable autosave generations retained per profile.
pub const AUTOSAVE_SLOT_COUNT: usize = 3;
pub(crate) const AUTOSAVE_MANIFEST_VERSION: u32 = 1;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const AUTOSAVE_MANIFEST_FILE: &str = "autosaves.json";

/// The authoritative list of autosaves published independently of manual saves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutosaveManifest {
    pub version: u32,
    pub saves: Vec<SaveGame>,
}

impl Default for AutosaveManifest {
    fn default() -> Self {
        Self {
            version: AUTOSAVE_MANIFEST_VERSION,
            saves: Vec::new(),
        }
    }
}

impl AutosaveManifest {
    /// Admission for a manifest that may carry rows rebuilt from payload
    /// headers. A row is either a complete producer entry or plainly
    /// header-only; a partial summary is a producer bug, never a rebuild.
    /// The display summary of a fresh entry is validated where its payload is
    /// available (`metadata_from_payload`), because a manifest legitimately
    /// mixes rebuilt rows with new generations.
    pub(crate) fn validate_identity(&self) -> Result<()> {
        if self.version != AUTOSAVE_MANIFEST_VERSION {
            bail!(
                "unsupported autosave manifest version: expected {}, got {}",
                AUTOSAVE_MANIFEST_VERSION,
                self.version
            );
        }
        if self.saves.len() > AUTOSAVE_SLOT_COUNT {
            bail!(
                "autosave manifest contains {} slots; policy permits {AUTOSAVE_SLOT_COUNT}",
                self.saves.len()
            );
        }
        let mut filenames = std::collections::BTreeSet::new();
        for save in &self.saves {
            save.validate_identity()?;
            if !save.has_no_campaign_summary() && save.validate_published_metadata().is_err() {
                bail!(
                    "autosave manifest entry {:?} has a partial campaign summary",
                    save.filename
                );
            }
            if !crate::savegame::is_generated_autosave_filename(&save.filename) {
                bail!(
                    "autosave manifest contains non-autosave filename {:?}",
                    save.filename
                );
            }
            if !filenames.insert(&save.filename) {
                bail!(
                    "autosave manifest contains duplicate filename {:?}",
                    save.filename
                );
            }
        }
        Ok(())
    }
}

/// Payloads a manifest rebuild could and could not decode. Callers decide
/// whether a partial manifest may be used: read-only may, a durable
/// replacement may not (orphan collection must never delete a skipped save).
pub(crate) struct AutosaveScan {
    pub(crate) manifest: AutosaveManifest,
    pub(crate) skipped: Vec<(String, String)>,
}

impl AutosaveScan {
    pub(crate) fn new(mut saves: Vec<SaveGame>, skipped: Vec<(String, String)>) -> Self {
        // The manifest is oldest-first: `staged_manifest` appends a new
        // generation and evicts from the front. Keep the newest slots in that
        // same order so a rebuilt manifest composes with later commits.
        saves.sort_by(|left, right| {
            (left.timestamp.parse::<u64>().ok(), left.filename.as_str())
                .cmp(&(right.timestamp.parse::<u64>().ok(), right.filename.as_str()))
        });
        let excess = saves.len().saturating_sub(AUTOSAVE_SLOT_COUNT);
        saves = saves.split_off(excess);
        Self {
            manifest: AutosaveManifest {
                version: AUTOSAVE_MANIFEST_VERSION,
                saves,
            },
            skipped,
        }
    }
}

pub(crate) fn staged_manifest(
    existing: AutosaveManifest,
    metadata: SaveGame,
) -> (AutosaveManifest, Vec<String>) {
    let mut saves = existing.saves;
    saves.retain(|save| save.filename != metadata.filename);
    saves.push(metadata);
    let remove_count = saves.len().saturating_sub(AUTOSAVE_SLOT_COUNT);
    let evicted_filenames = saves
        .drain(..remove_count)
        .map(|save| save.filename)
        .collect();
    (
        AutosaveManifest {
            version: AUTOSAVE_MANIFEST_VERSION,
            saves,
        },
        evicted_filenames,
    )
}

/// Commit one immutable generation. The closure ordering is the crash-safety
/// contract: payload first, manifest publication second, obsolete generation
/// cleanup only after the new manifest is durable. Cleanup failures cannot
/// roll back an already-published recovery point and are repaired by orphan
/// collection on the next open/write.
pub(crate) fn commit_generation(
    existing: AutosaveManifest,
    metadata: SaveGame,
    mut write_payload: impl FnMut() -> Result<()>,
    mut publish_manifest: impl FnMut(&AutosaveManifest) -> Result<()>,
    mut cleanup_generation: impl FnMut(&str) -> Result<()>,
) -> Result<AutosaveManifest> {
    // The new generation is a live producer entry; rows inherited from an
    // existing manifest may be cache-derived.
    metadata.validate_published_metadata()?;
    let (manifest, evicted_filenames) = staged_manifest(existing, metadata);
    manifest.validate_identity()?;
    write_payload().context("committing autosave payload before manifest publication")?;
    publish_manifest(&manifest).context("publishing autosave manifest after payload commit")?;
    for filename in evicted_filenames {
        if let Err(error) = cleanup_generation(&filename) {
            tracing::warn!(
                filename,
                "published autosave but could not remove rotated generation: {error:#}"
            );
        }
    }
    Ok(manifest)
}

pub(crate) fn validate_metadata_payload_binding(
    metadata: &SaveGame,
    payload: &GameSaveFile,
) -> Result<()> {
    if !crate::savegame::is_generated_autosave_filename(&metadata.filename) {
        bail!("published autosave metadata has an invalid filename");
    }
    if metadata.mission_id != payload.header.mission_id {
        bail!(
            "autosave {:?} mission mismatch: manifest {}, payload {}",
            metadata.filename,
            metadata.mission_id,
            payload.header.mission_id
        );
    }
    if metadata.version != payload.header.version {
        bail!(
            "autosave {:?} version mismatch: manifest {}, payload {}",
            metadata.filename,
            metadata.version,
            payload.header.version
        );
    }
    let timestamp = metadata.timestamp.parse::<u64>().with_context(|| {
        format!(
            "autosave {:?} manifest timestamp is not an unsigned integer",
            metadata.filename
        )
    })?;
    if timestamp != payload.header.timestamp_unix {
        bail!(
            "autosave {:?} timestamp mismatch: manifest {}, payload {}",
            metadata.filename,
            timestamp,
            payload.header.timestamp_unix
        );
    }
    Ok(())
}

pub(crate) fn validate_generated_filename(filename: &str) -> Result<()> {
    if !crate::savegame::is_generated_autosave_filename(filename) {
        bail!("invalid autosave storage filename {filename:?}");
    }
    Ok(())
}

/// Page-global localStorage namespace shared by every browser save slot.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn browser_namespace(save_directory: &str) -> String {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(save_directory.as_bytes());
    format!(
        "{BROWSER_STORAGE_PREFIX}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
    )
}

/// One localStorage key inside the page-global save namespace.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn browser_key(save_directory: &str, suffix: &str) -> String {
    format!("{}.{}", browser_namespace(save_directory), suffix)
}

#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn browser_autosave_filename_from_key<'a>(
    namespace: &str,
    key: &'a str,
) -> Option<&'a str> {
    let payload_prefix = format!("{namespace}.payload.");
    let thumbnail_prefix = format!("{namespace}.thumbnail.");
    let filename = key
        .strip_prefix(&payload_prefix)
        .or_else(|| key.strip_prefix(&thumbnail_prefix))?;
    crate::savegame::is_generated_autosave_filename(filename).then_some(filename)
}

// Browser autosaves use compressed, checksummed localStorage records. The
// browser's storage API commits each key atomically, and the separate manifest
// is published only after the immutable payload key succeeds.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) const BROWSER_STORAGE_PREFIX: &str = "robinhood.autosave.v1";

/// Version of the browser transport envelope around one stored value.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) const BROWSER_BLOB_VERSION: u32 = 1;

/// QuickSave and Continue share the autosave namespace but use their own key
/// suffix so the generated-autosave admission rules stay separate.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) mod browser_slots;

#[cfg(any(test, target_arch = "wasm32"))]
use crate::persistence_input::{
    BlobLimits, PersistenceInputError, ZSTD_WINDOW_LOG_MAX, base64_len, decode_zstd_bounded,
    validate_sha256_text, verify_sha256,
};

#[cfg(any(test, target_arch = "wasm32"))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BrowserBlob {
    pub(crate) version: u32,
    pub(crate) sha256: String,
    pub(crate) compressed_base64: String,
}

/// Verify, decompress and bound one blob; the caller decodes the payload.
///
/// The checksum can only be computed after decompression, so decompression is
/// bounded first: a bomb is refused by size before its hash is compared.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn open_browser_blob(encoded: &str, limits: BlobLimits) -> Result<String> {
    if encoded.len() > limits.encoded {
        return Err(PersistenceInputError::TooLarge {
            artifact: "browser autosave",
            limit: limits.encoded,
            actual: encoded.len() as u64,
        }
        .into());
    }
    let blob: BrowserBlob =
        serde_json::from_str(encoded).context("parsing browser autosave envelope")?;
    if blob.version != BROWSER_BLOB_VERSION {
        return Err(PersistenceInputError::UnsupportedEnvelopeVersion {
            artifact: "browser autosave",
            version: blob.version,
            expected: BROWSER_BLOB_VERSION,
        }
        .into());
    }
    validate_sha256_text("browser autosave", &blob.sha256)?;
    let compressed_limit = base64_len(limits.compressed);
    if blob.compressed_base64.len() > compressed_limit {
        return Err(PersistenceInputError::TooLarge {
            artifact: "browser autosave",
            limit: compressed_limit,
            actual: blob.compressed_base64.len() as u64,
        }
        .into());
    }
    let compressed = base64::read::DecoderReader::new(
        blob.compressed_base64.as_bytes(),
        &base64::engine::general_purpose::STANDARD,
    );
    let json = decode_zstd_bounded(
        compressed,
        limits.decoded,
        ZSTD_WINDOW_LOG_MAX,
        "browser autosave",
    )?;
    verify_sha256("browser autosave", &blob.sha256, &json)?;
    String::from_utf8(json).map_err(|_| {
        PersistenceInputError::NotUtf8 {
            artifact: "browser autosave",
        }
        .into()
    })
}

#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn encode_browser_blob<T: Serialize>(value: &T, limits: BlobLimits) -> Result<String> {
    use sha2::{Digest, Sha256};
    let json = serde_json::to_vec(value).context("serializing browser autosave value")?;
    if json.len() > limits.decoded {
        return Err(PersistenceInputError::TooLarge {
            artifact: "browser autosave",
            limit: limits.decoded,
            actual: json.len() as u64,
        }
        .into());
    }
    let mut encoded =
        base64::write::EncoderStringWriter::new(&base64::engine::general_purpose::STANDARD);
    zstd::stream::copy_encode(std::io::Cursor::new(&json), &mut encoded, 3)
        .context("compressing browser autosave value")?;
    let compressed_base64 = encoded.into_inner();
    let compressed_limit = base64_len(limits.compressed);
    if compressed_base64.len() > compressed_limit {
        return Err(PersistenceInputError::TooLarge {
            artifact: "browser autosave",
            limit: compressed_limit,
            actual: compressed_base64.len() as u64,
        }
        .into());
    }
    let blob = BrowserBlob {
        version: BROWSER_BLOB_VERSION,
        sha256: hex::encode(Sha256::digest(&json)),
        compressed_base64,
    };
    let encoded = serde_json::to_string(&blob).context("serializing browser autosave envelope")?;
    if encoded.len() > limits.encoded {
        return Err(PersistenceInputError::TooLarge {
            artifact: "browser autosave",
            limit: limits.encoded,
            actual: encoded.len() as u64,
        }
        .into());
    }
    Ok(encoded)
}

#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn decode_browser_blob<T: for<'de> Deserialize<'de>>(
    encoded: &str,
    limits: BlobLimits,
) -> Result<T> {
    let json = open_browser_blob(encoded, limits)?;
    serde_json::from_str(&json).context("parsing browser autosave value")
}

/// Seal one save in the shared storage envelope, then wrap it in the
/// browser transport blob. Browser payloads therefore carry the same
/// versioned, checksummed save envelope as native files.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn encode_browser_save(payload: &GameSaveFile) -> Result<String> {
    let sealed = payload.encode_storage()?;
    let sealed = String::from_utf8(sealed).context("sealed save envelope is not UTF-8")?;
    encode_browser_blob(&sealed, BlobLimits::SAVE)
}

/// Open one browser save blob and decode the sealed storage envelope inside
/// it. The blob checksum is verified during decompression; the save
/// envelope checksum is verified by `decode_persisted`.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn decode_browser_save(encoded: &str) -> Result<GameSaveFile> {
    let sealed: String = decode_browser_blob(encoded, BlobLimits::SAVE)?;
    GameSaveFile::decode_persisted(&sealed)
}

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
pub(crate) use browser::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence_input::{BlobLimits, PersistenceInputError, ZSTD_WINDOW_LOG_MAX};
    use sha2::{Digest, Sha256};

    const TEST_BLOB_LIMITS: BlobLimits = BlobLimits {
        encoded: 1024 * 1024,
        compressed: 1024 * 1024,
        decoded: 1024 * 1024,
    };

    fn blob(value: &[u8], declared: &str) -> String {
        use base64::Engine as _;
        serde_json::to_string(&BrowserBlob {
            version: BROWSER_BLOB_VERSION,
            sha256: declared.to_owned(),
            compressed_base64: base64::engine::general_purpose::STANDARD.encode(value),
        })
        .unwrap()
    }

    #[test]
    fn browser_blob_bomb_is_rejected_by_its_decode_limit() {
        let bomb = zstd::stream::encode_all(vec![b' '; 4096].as_slice(), 3).unwrap();
        // The checksum is deliberately wrong: the size bound must run first.
        let encoded = blob(&bomb, &"0".repeat(64));
        let limits = BlobLimits {
            decoded: 1024,
            ..TEST_BLOB_LIMITS
        };
        let error = open_browser_blob(&encoded, limits).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::DecompressedTooLarge { limit: 1024, .. })
        ));
    }

    #[test]
    fn browser_blob_window_is_bounded() {
        // Frame header descriptor 0: no content size, a window descriptor, no
        // checksum and no dictionary, followed by one empty last raw block.
        let frame = |window_log: u8| -> Vec<u8> {
            vec![
                0x28,
                0xb5,
                0x2f,
                0xfd,
                0x00,
                (window_log - 10) << 3,
                0x01,
                0x00,
                0x00,
            ]
        };
        for window_log in [20u8, 25] {
            let encoded = blob(&frame(window_log), &hex::encode(Sha256::digest(b"")));
            let result = open_browser_blob(&encoded, TEST_BLOB_LIMITS);
            if u32::from(window_log) <= ZSTD_WINDOW_LOG_MAX {
                assert_eq!(result.unwrap(), "");
            } else {
                assert!(result.is_err(), "window 2^{window_log} must exceed the cap");
            }
        }
    }

    #[test]
    fn browser_blob_envelope_is_bounded() {
        let limited = BlobLimits {
            encoded: 8,
            compressed: 8,
            decoded: 8,
        };
        let error = open_browser_blob(&"x".repeat(9), limited).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::TooLarge { .. })
        ));

        let encoded = blob(&[0u8; 16], &"0".repeat(64));
        let limited = BlobLimits {
            encoded: 1024,
            compressed: 3,
            decoded: 1024,
        };
        let error = open_browser_blob(&encoded, limited).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::TooLarge { .. })
        ));

        let encoded = serde_json::to_string(&BrowserBlob {
            version: BROWSER_BLOB_VERSION + 1,
            sha256: "0".repeat(64),
            compressed_base64: String::new(),
        })
        .unwrap();
        let error = open_browser_blob(&encoded, TEST_BLOB_LIMITS).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::UnsupportedEnvelopeVersion { version: 2, .. })
        ));

        let encoded = serde_json::to_string(&BrowserBlob {
            version: BROWSER_BLOB_VERSION,
            sha256: "0".repeat(63),
            compressed_base64: String::new(),
        })
        .unwrap();
        let error = open_browser_blob(&encoded, TEST_BLOB_LIMITS).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PersistenceInputError>(),
            Some(PersistenceInputError::MalformedEnvelope { .. })
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn oversize_native_autosave_manifest_reads_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let path = native::manifest_path(root);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(crate::persistence_input::AUTOSAVE_MANIFEST_BYTES as u64 + 1)
            .unwrap();
        drop(file);
        // An oversize manifest is refused as a cache without buffering it;
        // its evidence stays on disk for the streaming quarantine.
        let read = native::load_manifest(root).unwrap();
        assert!(matches!(
            read,
            crate::savegame::cache::CacheRead::Invalid {
                bytes: crate::savegame::cache::CacheBytes::OnDisk,
                ..
            }
        ));
    }
}
