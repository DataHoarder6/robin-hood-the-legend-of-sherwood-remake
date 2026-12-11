//! Browser QuickSave and Continue slots on page-global localStorage.
//!
//! The browser build has no desktop manual-save filesystem: `wasm32-unknown-
//! unknown` reports every `std::fs` operation as unsupported. Autosaves already
//! persist through localStorage with a compressed, checksummed envelope; these
//! two special slots reuse that backend instead of failing the quick-save key.

use super::{browser_key, decode_browser_save, encode_browser_save};
use crate::save_file::GameSaveFile;
use anyhow::{Context, Result};

/// The smallest storage surface a browser save slot needs. Native tests use an
/// in-memory implementation; the browser uses page-global localStorage.
pub(crate) trait QuickSlotStore {
    fn read(&self, key: &str) -> Result<Option<String>>;
    fn write(&self, key: &str, value: &str) -> Result<()>;
}

/// localStorage key of one durable QuickSave-family slot.
pub(crate) fn slot_key(save_directory: &str, filename: &str) -> String {
    browser_key(save_directory, &format!("slot.{filename}"))
}

/// Publish one immutable save payload to a browser slot.
pub(crate) fn write_payload<S: QuickSlotStore + ?Sized>(
    store: &S,
    save_directory: &str,
    filename: &str,
    save: &GameSaveFile,
) -> Result<()> {
    let value = encode_browser_save(save)
        .with_context(|| format!("encoding browser save slot {filename:?}"))?;
    store
        .write(&slot_key(save_directory, filename), &value)
        .map_err(|error| {
            anyhow::anyhow!(
                "browser storage limit reached writing save slot {filename:?}: {error}; free browser storage and retry"
            )
        })
}

/// Rotate the published QuickSave blob to ExQuickSave before the new capture is
/// written. A missing previous payload is not a failure; a storage rejection
/// is, and keeps its actionable message.
pub(crate) fn rotate_previous<S: QuickSlotStore + ?Sized>(
    store: &S,
    save_directory: &str,
) -> Result<()> {
    if let Some(value) = store.read(&slot_key(save_directory, "QuickSave"))? {
        store
            .write(&slot_key(save_directory, "ExQuickSave"), &value)
            .map_err(|error| {
                anyhow::anyhow!("browser storage limit reached rotating QuickSave: {error}; free browser storage and retry")
            })?;
    }
    Ok(())
}

/// Decode one immutable save payload from a browser slot.
pub(crate) fn read_payload<S: QuickSlotStore + ?Sized>(
    store: &S,
    save_directory: &str,
    filename: &str,
) -> Result<GameSaveFile> {
    let key = slot_key(save_directory, filename);
    let encoded = store
        .read(&key)?
        .with_context(|| format!("browser save slot {filename:?} is missing"))?;
    decode_browser_save(&encoded)
        .with_context(|| format!("decoding browser save slot {filename:?}"))
}

/// Does a browser slot hold a payload? Storage errors are not absence.
pub(crate) fn payload_exists<S: QuickSlotStore + ?Sized>(
    store: &S,
    save_directory: &str,
    filename: &str,
) -> Result<bool> {
    store
        .read(&slot_key(save_directory, filename))
        .map(|value| value.is_some())
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct BrowserSlotStore(crate::blob_store::BrowserLocalStorage);

#[cfg(target_arch = "wasm32")]
impl BrowserSlotStore {
    pub(crate) fn open() -> Result<Self> {
        crate::blob_store::BrowserLocalStorage::open()
            .map(Self)
            .map_err(|error| anyhow::anyhow!("browser localStorage is unavailable: {error}"))
    }
}

#[cfg(target_arch = "wasm32")]
impl QuickSlotStore for BrowserSlotStore {
    fn read(&self, key: &str) -> Result<Option<String>> {
        use crate::blob_store::BlobStore as _;
        self.0.read_text(key).map_err(|error| {
            anyhow::anyhow!(
                "reading browser save slot failed: {error}; retry or free browser storage"
            )
        })
    }

    fn write(&self, key: &str, value: &str) -> Result<()> {
        use crate::blob_store::BlobStore as _;
        self.0
            .write_text(key, value)
            .map_err(|error| anyhow::anyhow!("{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        QuickSlotStore, payload_exists, read_payload, rotate_previous, slot_key, write_payload,
    };
    use crate::save_file::GameSaveFile;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct MemoryStore {
        entries: RefCell<BTreeMap<String, String>>,
    }

    impl QuickSlotStore for MemoryStore {
        fn read(&self, key: &str) -> anyhow::Result<Option<String>> {
            Ok(self.entries.borrow().get(key).cloned())
        }

        fn write(&self, key: &str, value: &str) -> anyhow::Result<()> {
            self.entries
                .borrow_mut()
                .insert(key.to_owned(), value.to_owned());
            Ok(())
        }
    }

    struct QuotaStore;

    impl QuickSlotStore for QuotaStore {
        fn read(&self, _key: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }

        fn write(&self, _key: &str, _value: &str) -> anyhow::Result<()> {
            anyhow::bail!("QuotaExceededError: Failed to execute 'setItem' on 'Storage'")
        }
    }

    fn fixture() -> GameSaveFile {
        use robin_engine::campaign::Campaign;
        use robin_engine::engine::{Engine, LevelAssets, SimConfig};
        use robin_engine::mission::Mission;
        use robin_engine::profiles::{MissionProfile, ProfileManager};

        let mut profiles = ProfileManager::default();
        profiles.missions.push(MissionProfile {
            id: 17,
            mission_filename: "Mission_17".into(),
            proto_level_filename: "Map_17".into(),
            mission_name: "Mission 17".into(),
            ..MissionProfile::default()
        });
        let mut campaign = Campaign::default();
        campaign.missions.push(Mission {
            profile_idx: Some(0),
            ..Mission::default()
        });
        campaign.current_mission_idx = Some(0);
        campaign.snapshot_preselected_with_simulation(7, SimConfig::default());
        let mut assets = LevelAssets::new();
        assets.profile_manager = std::sync::Arc::new(profiles);
        let engine = Engine::new_for_test(800.0, 600.0, campaign, &mut assets).unwrap();
        let host = crate::host::Host::scratch(800.0, 600.0);
        GameSaveFile::capture(&engine, &host, 17, "quick".into())
    }

    #[test]
    fn browser_quick_save_writes_and_reads_quick_and_continue_slots() {
        let save = fixture();
        let store = MemoryStore::default();
        for filename in ["QuickSave", "Continue"] {
            write_payload(&store, "browser-save", filename, &save).unwrap();
            assert!(payload_exists(&store, "browser-save", filename).unwrap());
            let read = read_payload(&store, "browser-save", filename).unwrap();
            assert_eq!(
                serde_json::to_value(&read).unwrap(),
                serde_json::to_value(&save).unwrap()
            );
        }
        assert!(
            slot_key("browser-save", "QuickSave").starts_with(super::super::BROWSER_STORAGE_PREFIX)
        );
    }

    #[test]
    fn browser_autosave_written_before_coop_pause_fields_still_decodes() {
        use super::super::encode_browser_blob;
        use crate::persistence_input::BlobLimits;
        use serde_json::Value;
        use sha2::Digest;

        fn remove_coop_pause_fields(value: &mut Value) {
            match value {
                Value::Object(map) => {
                    for field in [
                        "coop_pause_active",
                        "coop_pause_frame",
                        "coop_pause_decision_id",
                    ] {
                        map.remove(field);
                    }
                    for child in map.values_mut() {
                        remove_coop_pause_fields(child);
                    }
                }
                Value::Array(values) => {
                    for child in values {
                        remove_coop_pause_fields(child);
                    }
                }
                _ => {}
            }
        }

        // Autosave slot 2 from the report was written before the
        // cooperative-pause aggregate existed, so its JSON has none of the
        // gate fields. Rebuild that payload from a current fixture. The
        // stored value is the sealed save envelope as a string, so the
        // fields must also leave the sealed inner payload; removing them
        // only from the outer blob breaks the envelope checksum on decode.
        let save = fixture();
        let sealed = String::from_utf8(save.encode_storage().unwrap()).unwrap();
        let mut envelope: Value = serde_json::from_str(&sealed).unwrap();
        let mut payload: Value = envelope["payload"].take();
        remove_coop_pause_fields(&mut payload);
        let legacy_payload = serde_json::to_string(&payload).unwrap();
        envelope["payload"] = serde_json::from_str(&legacy_payload).unwrap();
        envelope["sha256"] =
            Value::String(hex::encode(sha2::Sha256::digest(legacy_payload.as_bytes())));
        let legacy =
            encode_browser_blob(&serde_json::to_string(&envelope).unwrap(), BlobLimits::SAVE)
                .unwrap();

        let store = MemoryStore::default();
        let filename = "Autosave_1795546495_0000";
        store
            .write(&slot_key("browser-save", filename), &legacy)
            .unwrap();
        let loaded = read_payload(&store, "browser-save", filename)
            .expect("a pre-coop-pause autosave must still decode");
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&save).unwrap(),
            "the defaulted gate fields restore the unpaused gate"
        );
    }

    #[test]
    fn browser_quick_save_rotation_preserves_the_previous_payload() {
        let save = fixture();
        let store = MemoryStore::default();
        write_payload(&store, "browser-save", "QuickSave", &save).unwrap();
        rotate_previous(&store, "browser-save").unwrap();
        let rotated = read_payload(&store, "browser-save", "ExQuickSave").unwrap();
        assert_eq!(
            serde_json::to_value(rotated).unwrap(),
            serde_json::to_value(save).unwrap()
        );
    }

    #[test]
    fn browser_storage_limit_reports_an_actionable_error() {
        let save = fixture();
        let error = write_payload(&QuotaStore, "browser-save", "QuickSave", &save)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("browser storage limit reached"),
            "unexpected message: {error}"
        );
        assert!(
            error.contains("free browser storage and retry"),
            "the player must be told what to do: {error}"
        );
    }
}
