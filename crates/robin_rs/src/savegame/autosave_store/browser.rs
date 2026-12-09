use super::*;
use crate::blob_store::{BlobStore as _, BrowserLocalStorage};
use crate::persistence_input::BlobLimits;
use crate::savegame::cache::{CacheBytes, CacheRead};

pub(crate) fn load_manifest(save_directory: &str) -> Result<CacheRead<AutosaveManifest>> {
    let storage = BrowserLocalStorage::open()?;
    let key = browser_key(save_directory, "manifest");
    let Some(encoded) = storage
        .read_text(&key)
        .map_err(|error| anyhow::anyhow!("reading browser autosave manifest failed: {error}"))?
    else {
        return Ok(CacheRead::Missing);
    };
    match decode_manifest(&encoded) {
        Ok(manifest) => Ok(CacheRead::Loaded(manifest)),
        Err(problem) => Ok(CacheRead::Invalid {
            bytes: CacheBytes::Retained(encoded.into_bytes()),
            problem: format!("{problem:#}"),
        }),
    }
}

fn decode_manifest(encoded: &str) -> Result<AutosaveManifest> {
    let manifest: AutosaveManifest = decode_browser_blob(encoded, BlobLimits::MANIFEST)?;
    manifest.validate_identity()?;
    Ok(manifest)
}

/// Enumerate committed browser autosave payloads and rebuild their metadata
/// from the payload header. Undecodable payloads are reported, never removed.
pub(crate) fn rebuild_manifest(save_directory: &str) -> Result<AutosaveScan> {
    let storage = BrowserLocalStorage::open()?;
    let namespace = browser_namespace(save_directory);
    let payload_prefix = format!("{namespace}.payload.");
    let mut saves = Vec::new();
    let mut skipped = Vec::new();
    for key in storage
        .keys()
        .map_err(|error| anyhow::anyhow!("enumerating browser autosave storage failed: {error}"))?
    {
        let Some(filename) = key.strip_prefix(&payload_prefix) else {
            continue;
        };
        if !crate::savegame::is_generated_autosave_filename(filename) {
            continue;
        }
        let filename = filename.to_owned();
        let decoded = storage
            .read_text(&key)
            .map_err(|error| anyhow::anyhow!("reading browser autosave payload failed: {error}"))
            .and_then(|encoded| {
                encoded.with_context(|| format!("browser autosave payload {filename:?} is missing"))
            })
            .and_then(|encoded| {
                decode_browser_save(&encoded)
                    .with_context(|| format!("decoding browser autosave payload {filename:?}"))
            })
            .and_then(|payload| {
                SaveGame::from_header(&filename, &payload.header)
                    .with_context(|| format!("adopting browser autosave payload {filename:?}"))
            });
        match decoded {
            Ok(save) => saves.push(save),
            Err(error) => skipped.push((key, format!("{error:#}"))),
        }
    }
    Ok(AutosaveScan::new(saves, skipped))
}

/// Keep one quarantine copy per browser save namespace. The live manifest is
/// never removed here; replacing it is the caller's decision.
pub(crate) fn quarantine_manifest(save_directory: &str, bytes: &CacheBytes) -> Result<String> {
    let bytes = bytes.retained().context(
        "browser autosave manifest quarantine has no retained bytes; the browser reader bounds its own blob before decoding",
    )?;
    use sha2::{Digest, Sha256};

    let storage = BrowserLocalStorage::open()?;
    let namespace = browser_namespace(save_directory);
    let prefix = format!("{namespace}.manifest.quarantined-");
    let stale: Vec<String> = storage
        .keys()
        .map_err(|error| anyhow::anyhow!("enumerating browser autosave storage failed: {error}"))?
        .into_iter()
        .filter(|key| key.starts_with(&prefix))
        .collect();
    for key in stale {
        storage.remove(&key).map_err(|error| {
            anyhow::anyhow!("removing stale browser manifest quarantine: {error}")
        })?;
    }
    let text =
        std::str::from_utf8(bytes).context("browser autosave manifest quarantine is not UTF-8")?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let key = format!("{prefix}{}", hex::encode(&digest[..8]));
    storage.write_text(&key, text).map_err(|error| {
        anyhow::anyhow!("quarantining browser autosave manifest failed: {error}")
    })?;
    Ok(key)
}

pub(crate) fn persist_manifest(save_directory: &str, manifest: &AutosaveManifest) -> Result<()> {
    manifest.validate_identity()?;
    let storage = BrowserLocalStorage::open()?;
    let key = browser_key(save_directory, "manifest");
    let value = encode_browser_blob(manifest, BlobLimits::MANIFEST)?;
    storage
        .write_text(&key, &value)
        .map_err(|error| anyhow::anyhow!("publishing browser autosave manifest failed: {error}"))
}

pub(crate) fn persist_payload(
    save_directory: &str,
    filename: &str,
    payload: &GameSaveFile,
    thumbnail: Option<&Thumbnail>,
) -> Result<()> {
    validate_generated_filename(filename)?;
    let storage = BrowserLocalStorage::open()?;
    let payload_key = browser_key(save_directory, &format!("payload.{filename}"));
    let payload_value = encode_browser_save(payload)?;
    storage
        .write_text(&payload_key, &payload_value)
        .map_err(|error| anyhow::anyhow!("writing browser autosave payload failed: {error}"))?;
    if let Some(thumbnail) = thumbnail {
        let thumbnail_key = browser_key(save_directory, &format!("thumbnail.{filename}"));
        match encode_browser_blob(thumbnail, BlobLimits::THUMBNAIL) {
            Ok(thumbnail_value) => {
                if let Err(error) = storage.write_text(&thumbnail_key, &thumbnail_value) {
                    // Keep the payload loadable when browser quota permits
                    // the game state but not its optional preview image.
                    tracing::warn!(
                        filename,
                        "browser autosave thumbnail could not be written: {error}"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    filename,
                    "browser autosave thumbnail could not be encoded: {error:#}"
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn read_payload(save_directory: &str, filename: &str) -> Result<GameSaveFile> {
    validate_generated_filename(filename)?;
    let storage = BrowserLocalStorage::open()?;
    let key = browser_key(save_directory, &format!("payload.{filename}"));
    let encoded = storage
        .read_text(&key)
        .map_err(|error| anyhow::anyhow!("reading browser autosave payload failed: {error}"))?
        .with_context(|| format!("browser autosave payload {filename:?} is missing"))?;
    decode_browser_save(&encoded)
}

pub(crate) fn payload_exists(save_directory: &str, filename: &str) -> Result<bool> {
    validate_generated_filename(filename)?;
    let storage = BrowserLocalStorage::open()?;
    storage
        .read_text(&browser_key(save_directory, &format!("payload.{filename}")))
        .map(|value| value.is_some())
        .map_err(|error| anyhow::anyhow!("checking browser autosave payload failed: {error}"))
}

pub(crate) fn read_thumbnail(save_directory: &str, filename: &str) -> Result<Option<Thumbnail>> {
    validate_generated_filename(filename)?;
    let storage = BrowserLocalStorage::open()?;
    let key = browser_key(save_directory, &format!("thumbnail.{filename}"));
    let Some(encoded) = storage
        .read_text(&key)
        .map_err(|error| anyhow::anyhow!("reading browser autosave thumbnail failed: {error}"))?
    else {
        return Ok(None);
    };
    let thumbnail: Thumbnail = decode_browser_blob(&encoded, BlobLimits::THUMBNAIL)?;
    thumbnail.validate_layout()?;
    Ok(Some(thumbnail))
}

pub(crate) fn remove_payload(save_directory: &str, filename: &str) -> Result<()> {
    validate_generated_filename(filename)?;
    let storage = BrowserLocalStorage::open()?;
    for suffix in [
        format!("payload.{filename}"),
        format!("thumbnail.{filename}"),
    ] {
        storage
            .remove(&browser_key(save_directory, &suffix))
            .map_err(|error| anyhow::anyhow!("removing browser autosave failed: {error}"))?;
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
    let storage = BrowserLocalStorage::open()?;
    let namespace = browser_namespace(save_directory);
    let mut remove = Vec::new();
    for key in storage
        .keys()
        .map_err(|error| anyhow::anyhow!("enumerating browser autosave storage failed: {error}"))?
    {
        if let Some(filename) = browser_autosave_filename_from_key(&namespace, &key)
            && !referenced.contains(filename)
        {
            remove.push(key);
        }
    }
    for key in remove {
        storage.remove(&key).map_err(|error| {
            anyhow::anyhow!("removing orphan browser autosave {key:?} failed: {error}")
        })?;
    }
    Ok(())
}
