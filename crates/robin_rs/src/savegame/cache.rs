//! Shared vocabulary for the save metadata caches (`saves.json`,
//! `autosaves.json`). A cache is derived data: an unusable one is preserved for
//! inspection and rebuilt from the self-describing payloads, never trusted.
use std::io::Read as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use anyhow::Context as _;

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

/// Where an unusable cache's evidence lives. Retained bytes are already in
/// memory; a file over the admission limit was never read, so its evidence is
/// still on disk and must be quarantined by streaming it, never by buffering
/// it. The two shapes cannot be confused, so no caller can quarantine an
/// empty stand-in for a file it never read.
#[derive(Debug)]
pub(crate) enum CacheBytes {
    /// The exact cache bytes, retained for quarantine.
    Retained(Vec<u8>),
    /// The cache exceeded its read limit and stays only at its path; it is
    /// quarantined by a bounded streaming copy from that path.
    OnDisk,
}

impl CacheBytes {
    /// The retained bytes, when the reader kept them.
    pub(crate) fn retained(&self) -> Option<&[u8]> {
        match self {
            Self::Retained(bytes) => Some(bytes),
            Self::OnDisk => None,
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
    /// be quarantined before anything replaces the file, unless they stayed
    /// on disk because the reader refused to buffer an oversize file.
    Invalid { bytes: CacheBytes, problem: String },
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
                // The in-hand bytes are the bound: a candidate longer than
                // them cannot be the same evidence, so compare only after a
                // bounded read with limit `bytes.len()` refuses it (`read_bounded`
                // reads one byte past its limit to detect growth).
                let same = crate::persistence_input::read_bounded(
                    &candidate,
                    bytes.len(),
                    "quarantine candidate",
                )
                .ok()
                .as_deref()
                    == Some(bytes);
                if same {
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

/// Streaming quarantine for a cache file the reader refused to buffer (it
/// exceeded its admission limit). The live file is copied to the same
/// content-addressed name [`quarantine_cache_file`] would use, in bounded
/// chunks, and the copy is verified against the source before it counts as
/// quarantined. Memory stays bounded regardless of the source size: one
/// digest pass, then one chunked copy, then a digest-and-length comparison.
/// Like [`quarantine_cache_file`], the live file is never moved or deleted,
/// so a later failure leaves it in place for the next attempt.
pub(super) fn quarantine_cache_file_on_disk(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("cache path {} has no UTF-8 file name", path.display()))?;
    let (digest, source_len) = hash_streaming(path)?;
    let tag = hex::encode(&digest[..8]);
    let mut suffix = 0u32;
    loop {
        let candidate_name = if suffix == 0 {
            format!(".quarantined-{name}-{tag}")
        } else {
            format!(".quarantined-{name}-{tag}-{suffix}")
        };
        let candidate = path.with_file_name(candidate_name);
        match copy_file_create_new(path, &candidate) {
            Ok(()) => {
                if let Err(problem) = verify_streaming_copy(path, &candidate, &digest, source_len) {
                    // The source changed between the hash and copy passes, so
                    // this copy is not the evidence its name claims: remove
                    // it rather than poison that content-addressed name for
                    // every later attempt at the same evidence. A removal
                    // failure must not mask the verify error; the next attempt
                    // still advances past a stale candidate.
                    let _ = std::fs::remove_file(&candidate);
                    return Err(format!(
                        "quarantining {} as {}: {problem}",
                        path.display(),
                        candidate.display()
                    ));
                }
                return Ok(candidate);
            }
            Err(error) if already_exists(&error) => {
                if same_streaming_file(&candidate, &digest, source_len) {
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

/// Quarantine whichever evidence an unusable cache left: retained bytes go
/// through the in-memory path, an oversize file through the streaming copy.
pub(super) fn quarantine_invalid_cache(path: &Path, bytes: &CacheBytes) -> Result<PathBuf, String> {
    match bytes.retained() {
        Some(bytes) => quarantine_cache_file(path, bytes),
        None => quarantine_cache_file_on_disk(path),
    }
}

fn hash_streaming(path: &Path) -> Result<([u8; 32], u64), String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("hashing {} for quarantine: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("hashing {} for quarantine: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| format!("{} exceeds the addressable size", path.display()))?;
    }
    Ok((hasher.finalize().into(), total))
}

fn copy_file_create_new(source: &Path, destination: &Path) -> Result<(), anyhow::Error> {
    let input = std::fs::File::open(source)
        .map_err(|error| anyhow::Error::new(error))
        .with_context(|| format!("opening quarantine source {}", source.display()))?;
    // `atomic_copy` replaces its destination; quarantine must never clobber
    // an earlier copy, so stage through the create-new publication policy.
    crate::save_file::atomic_write_reader_new(destination, input)
}

fn verify_streaming_copy(
    source: &Path,
    candidate: &Path,
    digest: &[u8; 32],
    source_len: u64,
) -> Result<(), String> {
    let (candidate_digest, candidate_len) = hash_streaming(candidate)?;
    if candidate_digest == *digest && candidate_len == source_len {
        Ok(())
    } else {
        Err(format!(
            "quarantine copy of {} does not match the source ({} bytes copied, {} expected)",
            source.display(),
            candidate_len,
            source_len
        ))
    }
}

fn same_streaming_file(candidate: &Path, digest: &[u8; 32], source_len: u64) -> bool {
    match hash_streaming(candidate) {
        Ok((candidate_digest, candidate_len)) => {
            candidate_digest == *digest && candidate_len == source_len
        }
        Err(_) => false,
    }
}
