use super::*;
use crate::savegame::cache::{CacheBytes, CacheRead, quarantine_invalid_cache};

pub(crate) fn manifest_path(save_directory: &str) -> PathBuf {
    Path::new(save_directory).join(AUTOSAVE_MANIFEST_FILE)
}

pub(crate) fn load_manifest(save_directory: &str) -> Result<CacheRead<AutosaveManifest>> {
    use crate::persistence_input::{AUTOSAVE_MANIFEST_BYTES, PersistenceInputError, read_bounded};

    let path = manifest_path(save_directory);
    let bytes = match read_bounded(&path, AUTOSAVE_MANIFEST_BYTES, "autosave manifest") {
        Ok(bytes) => bytes,
        Err(PersistenceInputError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CacheRead::Missing);
        }
        Err(PersistenceInputError::TooLarge { .. }) => {
            // Never buffer an oversize manifest. Its evidence stays at its
            // path and is quarantined by a bounded streaming copy before
            // anything replaces the file.
            return Ok(CacheRead::Invalid {
                bytes: CacheBytes::OnDisk,
                problem: format!(
                    "autosave manifest exceeds the {AUTOSAVE_MANIFEST_BYTES}-byte metadata limit"
                ),
            });
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    match decode_manifest(&bytes) {
        Ok(manifest) => Ok(CacheRead::Loaded(manifest)),
        Err(problem) => Ok(CacheRead::Invalid {
            bytes: CacheBytes::Retained(bytes),
            problem: format!("{problem:#}"),
        }),
    }
}

fn decode_manifest(bytes: &[u8]) -> Result<AutosaveManifest> {
    let manifest: AutosaveManifest =
        serde_json::from_slice(bytes).context("parsing autosave manifest")?;
    manifest.validate_identity()?;
    Ok(manifest)
}

/// Enumerate committed autosave payloads and rebuild their metadata from the
/// payload header. Undecodable payloads are reported, never deleted.
pub(crate) fn rebuild_manifest(save_directory: &str) -> Result<AutosaveScan> {
    let directory = Path::new(save_directory);
    // A fresh profile has no save directory yet: a missing manifest over a
    // missing directory is an empty store, not a rebuild failure.
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AutosaveScan::new(Vec::new(), Vec::new()));
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("enumerating autosave directory {}", directory.display())
            });
        }
    };
    let mut saves = Vec::new();
    let mut skipped = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| {
            format!(
                "reading an entry from autosave directory {}",
                directory.display()
            )
        })?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type for {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if !crate::savegame::is_generated_autosave_filename(stem) {
            continue;
        }
        let filename = stem.to_owned();
        match crate::save_file::SaveHeader::read_from_payload(&entry.path())
            .and_then(|header| SaveGame::from_header(&filename, &header))
        {
            Ok(save) => saves.push(save),
            Err(error) => skipped.push((name, format!("{error:#}"))),
        }
    }
    Ok(AutosaveScan::new(saves, skipped))
}

/// Preserve an unusable manifest beside the live one. Never moves it: a later
/// failure leaves the original in place for the next attempt.
pub(crate) fn quarantine_manifest(save_directory: &str, bytes: &CacheBytes) -> Result<String> {
    let path = manifest_path(save_directory);
    Ok(quarantine_invalid_cache(&path, bytes)
        .map_err(anyhow::Error::msg)?
        .display()
        .to_string())
}

pub(crate) fn persist_manifest(save_directory: &str, manifest: &AutosaveManifest) -> Result<()> {
    manifest.validate_identity()?;
    let bytes = serde_json::to_vec_pretty(manifest).context("serializing autosave manifest")?;
    crate::save_file::atomic_write(&manifest_path(save_directory), &bytes)
}

pub(crate) fn persist_payload(
    save_directory: &str,
    filename: &str,
    payload: &GameSaveFile,
    thumbnail: Option<&Thumbnail>,
) -> Result<()> {
    validate_generated_filename(filename)?;
    let path = Path::new(save_directory)
        .join(filename)
        .with_extension("json");
    payload.write_to(&path)?;
    if let Some(thumbnail) = thumbnail {
        let path = Path::new(save_directory).join(format!("{filename}_thumb.png"));
        if let Err(error) = thumbnail.write_to(&path) {
            // A thumbnail is auxiliary: never discard a valid recovery point
            // because its preview could not be written, but do report it.
            tracing::warn!(
                filename,
                "autosave thumbnail could not be written: {error:#}"
            );
        }
    }
    Ok(())
}

pub(crate) fn read_payload(save_directory: &str, filename: &str) -> Result<GameSaveFile> {
    validate_generated_filename(filename)?;
    GameSaveFile::read_from(
        &Path::new(save_directory)
            .join(filename)
            .with_extension("json"),
    )
}

pub(crate) fn payload_exists(save_directory: &str, filename: &str) -> Result<bool> {
    validate_generated_filename(filename)?;
    let path = Path::new(save_directory)
        .join(filename)
        .with_extension("json");
    path.try_exists()
        .with_context(|| format!("checking autosave payload {}", path.display()))
}

pub(crate) fn read_thumbnail(save_directory: &str, filename: &str) -> Result<Option<Thumbnail>> {
    validate_generated_filename(filename)?;
    let path = Path::new(save_directory).join(format!("{filename}_thumb.png"));
    Thumbnail::read_optional_from(&path)
}

pub(crate) fn remove_payload(save_directory: &str, filename: &str) -> Result<()> {
    validate_generated_filename(filename)?;
    for path in [
        Path::new(save_directory)
            .join(filename)
            .with_extension("json"),
        Path::new(save_directory).join(format!("{filename}_thumb.png")),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
        }
    }
    Ok(())
}

pub(crate) fn garbage_collect_orphans(
    save_directory: &str,
    manifest: &AutosaveManifest,
) -> Result<()> {
    let referenced: BTreeSet<_> = manifest
        .saves
        .iter()
        .map(|save| save.filename.as_str())
        .collect();
    let directory = Path::new(save_directory);
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("enumerating autosave directory {}", directory.display())
            });
        }
    };
    for entry in entries {
        let entry = entry.with_context(|| {
            format!(
                "reading an entry from autosave directory {}",
                directory.display()
            )
        })?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type for {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let orphan = generated_filename_from_storage_name(name)
            .is_some_and(|filename| !referenced.contains(filename));
        let interrupted_stage = name.starts_with(".robin-autosave-staging-");
        if orphan || interrupted_stage {
            std::fs::remove_file(entry.path()).with_context(|| {
                format!(
                    "removing orphan autosave artifact {}",
                    entry.path().display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) fn generated_filename_from_storage_name(name: &str) -> Option<&str> {
    let filename = name
        .strip_suffix("_thumb.png")
        .or_else(|| name.strip_suffix(".json"))?;
    crate::savegame::is_generated_autosave_filename(filename).then_some(filename)
}
