//! Admission control for persisted player state.
//!
//! Every persisted artifact is attacker-influenced: a save, a profile archive,
//! a thumbnail or a browser blob can be replaced on disk or in localStorage.
//! The ceiling for each artifact class lives here once, and every reader
//! enforces it before it allocates from the input's own claims.

use std::io::Read;
use std::path::Path;

/// One ceiling per persisted artifact class. These are policy, not
/// measurements; each is enforced before allocation and again after the read.
pub(crate) const SAVE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const THUMBNAIL_PNG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const PROFILE_ARCHIVE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const AUTOSAVE_MANIFEST_BYTES: usize = 1024 * 1024;
/// Ceiling for the save index and the small recovery receipts beside it:
/// both are metadata documents, never payloads, so the manifest ceiling is
/// the right class for them.
pub(crate) const SAVE_INDEX_BYTES: usize = AUTOSAVE_MANIFEST_BYTES;

/// Why one persisted input was refused before it was trusted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PersistenceInputError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{artifact} is {actual} bytes; the limit is {limit}")]
    TooLarge {
        artifact: &'static str,
        limit: usize,
        actual: u64,
    },
    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    #[error("{artifact} expands past the {limit}-byte limit")]
    DecompressedTooLarge {
        artifact: &'static str,
        limit: usize,
    },
    #[error("{artifact} envelope version {version} is unsupported; expected {expected}")]
    UnsupportedEnvelopeVersion {
        artifact: &'static str,
        version: u32,
        expected: u32,
    },
    #[error("{artifact} checksum mismatch: expected {expected}, computed {actual}")]
    ChecksumMismatch {
        artifact: &'static str,
        expected: String,
        actual: String,
    },
    #[error("{artifact} envelope is malformed: {detail}")]
    MalformedEnvelope {
        artifact: &'static str,
        detail: &'static str,
    },
    #[error("{artifact} is not UTF-8")]
    NotUtf8 { artifact: &'static str },
}

/// Cleanup of one refused input keeps the caller's error kind: a filesystem
/// error stays a filesystem error, and every refusal about content becomes
/// `InvalidData`.
impl From<PersistenceInputError> for std::io::Error {
    fn from(error: PersistenceInputError) -> Self {
        match error {
            PersistenceInputError::Io(error) => error,
            other => std::io::Error::new(std::io::ErrorKind::InvalidData, other),
        }
    }
}

/// Read at most `limit` bytes of one regular file.
///
/// The metadata check refuses a large file before anything is allocated, and
/// the `take(limit + 1)` plus second length check refuse a file that grows
/// between the metadata sample and the read.
pub(crate) fn read_bounded(
    path: &Path,
    limit: usize,
    artifact: &'static str,
) -> Result<Vec<u8>, PersistenceInputError> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(PersistenceInputError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{artifact} is not a regular file: {}", path.display()),
        )));
    }
    if metadata.len() > limit as u64 {
        return Err(PersistenceInputError::TooLarge {
            artifact,
            limit,
            actual: metadata.len(),
        });
    }
    let capacity =
        usize::try_from(metadata.len()).expect("length was checked against the usize limit above");
    let mut bytes = Vec::with_capacity(capacity);
    Read::by_ref(&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(PersistenceInputError::TooLarge {
            artifact,
            limit,
            actual: bytes.len() as u64,
        });
    }
    Ok(bytes)
}

/// Read one bounded file as UTF-8.
pub(crate) fn read_utf8(
    path: &Path,
    limit: usize,
    artifact: &'static str,
) -> Result<String, PersistenceInputError> {
    let bytes = read_bounded(path, limit, artifact)?;
    String::from_utf8(bytes).map_err(|_| PersistenceInputError::NotUtf8 { artifact })
}

/// Zstd decode bounded by output bytes and by declared window.
///
/// The window option bounds the frame's own allocation, and the `take` bounds
/// the decompressed output, so a small frame cannot expand into an unbounded
/// buffer before the caller checks anything about it.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn decode_zstd_bounded(
    compressed: impl Read,
    max_output: usize,
    max_window_log: u32,
    artifact: &'static str,
) -> Result<Vec<u8>, PersistenceInputError> {
    let mut decoder = zstd::stream::read::Decoder::new(compressed)?;
    decoder.window_log_max(max_window_log)?;
    let mut output = Vec::new();
    let read_limit = u64::try_from(max_output)
        .expect("usize output limit fits in u64")
        .saturating_add(1);
    decoder.take(read_limit).read_to_end(&mut output)?;
    if output.len() > max_output {
        return Err(PersistenceInputError::DecompressedTooLarge {
            artifact,
            limit: max_output,
        });
    }
    Ok(output)
}

/// The maximum zstd window a browser blob may declare. Same cap replay
/// admission uses; a higher-level encoder must move it in the same commit.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) const ZSTD_WINDOW_LOG_MAX: u32 = 24;

/// Ceilings for one base64-in-JSON browser blob: the encoded string, the
/// base64-decoded zstd bytes, and the decompressed value.
#[cfg(any(test, target_arch = "wasm32"))]
#[derive(Clone, Copy)]
pub(crate) struct BlobLimits {
    pub(crate) encoded: usize,
    pub(crate) compressed: usize,
    pub(crate) decoded: usize,
}

/// Exact base64 length of `bytes` padded to a four-character block.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) const fn base64_len(bytes: usize) -> usize {
    bytes.saturating_add(2) / 3 * 4
}

#[cfg(any(test, target_arch = "wasm32"))]
impl BlobLimits {
    pub(crate) const SAVE: Self = Self {
        decoded: SAVE_DOCUMENT_BYTES,
        // Zstd frame and base64 overhead over the bounded payload.
        compressed: SAVE_DOCUMENT_BYTES + 1024 * 1024,
        encoded: base64_len(SAVE_DOCUMENT_BYTES + 1024 * 1024) + 4096,
    };
    #[cfg(target_arch = "wasm32")]
    pub(crate) const THUMBNAIL: Self = Self {
        decoded: THUMBNAIL_PNG_BYTES,
        compressed: 5 * 1024 * 1024,
        encoded: 8 * 1024 * 1024,
    };
    #[cfg(target_arch = "wasm32")]
    pub(crate) const MANIFEST: Self = Self {
        decoded: AUTOSAVE_MANIFEST_BYTES,
        compressed: 2 * 1024 * 1024,
        encoded: 3 * 1024 * 1024,
    };
}

/// Require `declared` to be the shape of a sha256 digest before it is compared.
pub(crate) fn validate_sha256_text(
    artifact: &'static str,
    declared: &str,
) -> Result<(), PersistenceInputError> {
    if declared.len() != 64 || !declared.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PersistenceInputError::MalformedEnvelope {
            artifact,
            detail: "sha256 is not 64 hexadecimal characters",
        });
    }
    Ok(())
}

/// Verify one declared sha256 digest over the exact bytes it describes.
pub(crate) fn verify_sha256(
    artifact: &'static str,
    declared: &str,
    payload: &[u8],
) -> Result<(), PersistenceInputError> {
    use sha2::{Digest, Sha256};
    let actual = hex::encode(Sha256::digest(payload));
    if actual != declared {
        return Err(PersistenceInputError::ChecksumMismatch {
            artifact,
            expected: declared.to_owned(),
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_read_rejects_a_file_over_its_limit_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oversized");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(17).unwrap();
        drop(file);
        let error = read_bounded(&path, 16, "fixture").unwrap_err();
        assert!(matches!(
            error,
            PersistenceInputError::TooLarge {
                artifact: "fixture",
                limit: 16,
                actual: 17
            }
        ));

        let missing = read_bounded(&directory.path().join("missing"), 16, "fixture").unwrap_err();
        let error = match missing {
            PersistenceInputError::Io(error) => error,
            other => panic!("a missing file must keep its io error: {other:?}"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn bounded_zstd_stops_at_the_output_limit_and_the_window_limit() {
        let bomb = zstd::stream::encode_all(vec![b' '; 4096].as_slice(), 3).unwrap();
        let error =
            decode_zstd_bounded(bomb.as_slice(), 1024, ZSTD_WINDOW_LOG_MAX, "fixture").unwrap_err();
        assert!(matches!(
            error,
            PersistenceInputError::DecompressedTooLarge {
                artifact: "fixture",
                limit: 1024
            }
        ));

        let payload = zstd::stream::encode_all(b"payload".as_slice(), 3).unwrap();
        assert_eq!(
            decode_zstd_bounded(payload.as_slice(), 1024, ZSTD_WINDOW_LOG_MAX, "fixture").unwrap(),
            b"payload".as_slice()
        );

        // A forged frame that declares a window past the cap is refused even
        // though its only block is empty.
        let forged: [u8; 9] = [
            0x28,
            0xb5,
            0x2f,
            0xfd,
            0x00,
            (25 - 10) << 3,
            0x01,
            0x00,
            0x00,
        ];
        assert!(
            decode_zstd_bounded(forged.as_slice(), 1024, ZSTD_WINDOW_LOG_MAX, "fixture").is_err()
        );
    }

    #[test]
    fn sha256_mismatch_names_the_artifact() {
        use sha2::{Digest, Sha256};
        let declared = hex::encode(Sha256::digest(b"payload"));
        verify_sha256("fixture", &declared, b"payload").unwrap();
        let error = verify_sha256("fixture", &declared, b"other").unwrap_err();
        assert!(matches!(
            error,
            PersistenceInputError::ChecksumMismatch {
                artifact: "fixture",
                ..
            }
        ));
    }
}
