//! Shared vocabulary for the save metadata caches (`saves.json`,
//! `autosaves.json`). A cache is derived data: an unusable one is preserved for
//! inspection and rebuilt from the self-describing payloads, never trusted.
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::SaveGame;

/// How much metadata an entry must carry to be admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// A producer that holds the payload: identity plus the display summary.
    Published,
    /// A metadata cache rebuilt from payload headers: identity only, because
    /// the campaign summary is not part of a header.
    Cached,
}

impl Admission {
    pub(super) fn validate(self, save: &SaveGame) -> anyhow::Result<()> {
        match self {
            Self::Published => save.validate_published_metadata(),
            Self::Cached => save.validate_identity(),
        }
    }
}

/// Outcome of reading one metadata cache file.
pub(crate) enum CacheRead<T> {
    /// No cache exists; callers seed from what the store already knows.
    Missing,
    /// The cache parsed and declared the schema this build understands.
    Loaded(T),
    /// The cache existed but is not usable. Its bytes are retained so they can
    /// be quarantined before anything replaces the file.
    Invalid { bytes: Vec<u8>, problem: String },
}

/// Preserve unusable cache bytes next to their origin under a content-addressed
/// name. The live file is never moved or deleted: a later receipt or
/// publication failure leaves it in place for the next attempt, and a retry of
/// the same content reuses the same quarantine copy.
pub(super) fn quarantine_cache_file(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("cache path {} has no UTF-8 file name", path.display()))?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let tag = hex::encode(&digest[..8]);
    let mut suffix = 0u32;
    loop {
        let candidate_name = if suffix == 0 {
            format!(".quarantined-{name}-{tag}")
        } else {
            format!(".quarantined-{name}-{tag}-{suffix}")
        };
        let candidate = path.with_file_name(candidate_name);
        match crate::save_file::atomic_write_new(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(error) if already_exists(&error) => {
                if std::fs::read(&candidate).ok().as_deref() == Some(bytes) {
                    return Ok(candidate);
                }
                suffix = suffix
                    .checked_add(1)
                    .ok_or_else(|| format!("quarantine suffix space exhausted for {name}"))?;
            }
            Err(error) => {
                return Err(format!(
                    "quarantining {} as {}: {error:#}",
                    path.display(),
                    candidate.display()
                ));
            }
        }
    }
}

fn already_exists(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
    })
}
