//! Platform-owned persistence for pure engine profile values.
//!
//! The store selects authority at application initialization. The legacy
//! manager's serialized save_directory remains wire-compatible metadata and
//! cannot redirect an already-created store.
use robin_engine::player_profile::{DifficultyLevel, PlayerProfileManager};
use serde::Deserializer as _;
use serde::{Deserialize, Serialize};

#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(not(target_arch = "wasm32"))]
mod native;

#[derive(Debug, Serialize, Deserialize)]
pub enum PlayerProfileStore {
    #[cfg(not(target_arch = "wasm32"))]
    Native {
        directory: std::path::PathBuf,
    },
    #[cfg(target_arch = "wasm32")]
    Browser {
        directory: String,
    },
    Unavailable {
        reason: String,
    },
}

impl Default for PlayerProfileStore {
    fn default() -> Self {
        Self::unavailable("profile persistence authority is unavailable in a deserialized context")
    }
}

/// Platform modules supply `for_directory`, `directory`, `load_existing`,
/// `publish` and `move_profile_saves` with identical signatures.
impl PlayerProfileStore {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    /// Missing storage creates and durably writes the original single Robin
    /// default. Corruption and unavailable storage are errors, not defaults.
    pub fn load(&self) -> std::io::Result<PlayerProfileManager> {
        let directory = self.directory()?;
        if let Some(manager) = self.load_existing(directory)? {
            return Ok(manager);
        }
        let mut manager = PlayerProfileManager::new(directory.to_owned());
        let index = manager.create_profile("Robin".into(), DifficultyLevel::Medium);
        manager.set_active(index);
        manager.default_profiles = true;
        self.save(&manager)?;
        Ok(manager)
    }

    /// Persist this snapshot without changing the caller's in-memory state.
    /// Invalid snapshots are rejected before touching the existing archive.
    /// Native publication failures include their publication stage in the
    /// error; retain and retry the desired snapshot even when replacement was
    /// visible but its directory synchronization could not be confirmed.
    pub fn save(&self, manager: &PlayerProfileManager) -> std::io::Result<()> {
        if manager.save_directory != self.directory()? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "player-profile directory differs from its initialized persistence authority",
            ));
        }
        self.publish(manager)
    }

    /// Rename saves aside before publishing deletion. They remain recoverable:
    /// the profile archive itself decides whether startup must restore them.
    pub(crate) fn quarantine_profile_saves(&self, profile_id: u32) -> std::io::Result<()> {
        self.move_profile_saves(profile_id, false)
    }

    pub(crate) fn restore_profile_saves(&self, profile_id: u32) -> std::io::Result<()> {
        self.move_profile_saves(profile_id, true)
    }

    pub(crate) fn restore_interrupted_deletions(
        &self,
        profiles: &PlayerProfileManager,
    ) -> std::io::Result<()> {
        for profile in &profiles.profiles {
            self.restore_profile_saves(profile.id)?;
        }
        Ok(())
    }
}

fn finish_loading_archive(
    mut manager: PlayerProfileManager,
    directory: &str,
) -> std::io::Result<PlayerProfileManager> {
    manager
        .validate_archive()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    manager.save_directory = directory.into();
    Ok(manager)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::native::decode_native_archive;
    use super::*;
    use std::fs;

    #[test]
    fn native_and_browser_decoders_share_archive_admission() {
        let mut manager = PlayerProfileManager::new("obsolete-directory".into());
        manager.create_profile("Robin 雪".into(), DifficultyLevel::Medium);
        manager.set_active(0);
        for active_index in [0, 99] {
            manager.active_index = Some(active_index);
            let mut native = vec![b' '; 8193];
            native.extend(serde_json::to_vec(&manager).unwrap());
            // Publication refuses the tampered manager, so the 99 case seals
            // it by hand with a correct sha256: only semantic admission
            // (`validate_archive`) can then reject it, on both arms alike.
            let browser = if active_index == 0 {
                encode_profile_archive(&manager).unwrap()
            } else {
                use sha2::{Digest, Sha256};
                let manager_json = serde_json::to_string(&manager).unwrap();
                let manager_raw = serde_json::value::RawValue::from_string(manager_json).unwrap();
                let sha256 = hex::encode(Sha256::digest(manager_raw.get().as_bytes()));
                serde_json::to_string(&ProfileArchiveEnvelope {
                    schema_version: PROFILE_ARCHIVE_SCHEMA_VERSION,
                    sha256,
                    manager: &manager_raw,
                })
                .unwrap()
            };
            let native =
                decode_native_archive(std::io::BufReader::new(native.as_slice()), "selected");
            let browser = decode_profile_archive(&browser, "selected");
            if active_index == 0 {
                let native = native.unwrap();
                let (browser, _) = browser.unwrap();
                assert_eq!(native.save_directory, "selected");
                assert_eq!(
                    serde_json::to_value(native).unwrap(),
                    serde_json::to_value(browser).unwrap()
                );
            } else {
                for error in [native.unwrap_err(), browser.unwrap_err()] {
                    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                    assert!(
                        error
                            .to_string()
                            .contains("invalid active player-profile index"),
                        "{error}"
                    );
                }
            }
        }
    }

    #[test]
    fn native_decoder_distinguishes_read_errors_from_invalid_json() {
        #[derive(Serialize, Deserialize)]
        struct FailedRead;
        impl std::io::Read for FailedRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected read failure",
                ))
            }
        }
        assert_eq!(
            decode_native_archive(FailedRead, "selected")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        for bytes in [b"".as_slice(), b"{", &[0xff]] {
            assert_eq!(
                decode_native_archive(bytes, "selected").unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn directory_lookup_borrows_the_selected_storage_path() {
        let store = PlayerProfileStore::for_directory("selected-profile-root");
        let PlayerProfileStore::Native { directory } = &store else {
            panic!("expected native profile storage");
        };
        assert!(std::ptr::eq(
            store.directory().unwrap(),
            directory.to_str().unwrap()
        ));
        assert!(
            PlayerProfileStore::unavailable("no authority")
                .directory()
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_storage_authority_is_rejected_before_filesystem_changes() {
        use std::os::unix::ffi::OsStringExt;
        let root = tempfile::tempdir().unwrap();
        let directory = root
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'p', 0xff]));
        let store = PlayerProfileStore::Native {
            directory: directory.clone(),
        };
        let manager = PlayerProfileManager::new(directory.to_string_lossy().into_owned());
        for result in [
            store.directory().map(|_| ()),
            store.load().map(|_| ()),
            store.save(&manager),
            store.quarantine_profile_saves(0),
            store.restore_profile_saves(0),
        ] {
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn profile_archive_decides_recovery_of_interrupted_save_rename() {
        for committed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let store = PlayerProfileStore::for_directory(root.path().to_str().unwrap());
            let mut profiles = store.load().unwrap();
            profiles.create_profile("Marian".into(), DifficultyLevel::Hard);
            store.save(&profiles).unwrap();
            let saves = root.path().join("Profile_000");
            fs::create_dir(&saves).unwrap();
            fs::write(saves.join("QuickSave.json"), b"precious save").unwrap();
            store.quarantine_profile_saves(0).unwrap();
            if committed {
                profiles.delete_profile(0);
                profiles.set_active(0);
                store.save(&profiles).unwrap();
            }
            // Reopen exactly as startup would after the process died.
            let restarted = PlayerProfileStore::for_directory(root.path().to_str().unwrap());
            let loaded = restarted.load().unwrap();
            restarted.restore_interrupted_deletions(&loaded).unwrap();
            assert_eq!(
                loaded.profiles.iter().any(|profile| profile.id == 0),
                !committed
            );
            let retained = if committed {
                root.path().join(".deleted-Profile_000/QuickSave.json")
            } else {
                saves.join("QuickSave.json")
            };
            assert_eq!(fs::read(retained).unwrap(), b"precious save");
            assert_eq!(saves.exists(), !committed);
            restarted.restore_interrupted_deletions(&loaded).unwrap(); // Recovery is idempotent.
        }
    }

    #[test]
    fn recovery_never_overwrites_a_conflicting_save_directory() {
        let root = tempfile::tempdir().unwrap();
        let store = PlayerProfileStore::for_directory(root.path().to_str().unwrap());
        store.load().unwrap();
        let live = root.path().join("Profile_000");
        fs::create_dir(&live).unwrap();
        fs::write(live.join("old"), b"old").unwrap();
        store.quarantine_profile_saves(0).unwrap();
        fs::create_dir(&live).unwrap();
        fs::write(live.join("new"), b"new").unwrap();
        assert!(
            store
                .restore_interrupted_deletions(&store.load().unwrap())
                .unwrap_err()
                .to_string()
                .contains("refusing to replace")
        );
        assert_eq!(fs::read(live.join("new")).unwrap(), b"new");
        assert_eq!(
            fs::read(root.path().join(".deleted-Profile_000/old")).unwrap(),
            b"old"
        );
    }

    #[test]
    fn restart_ignores_incomplete_staging_without_regenerating_identity() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().to_str().unwrap();
        let store = PlayerProfileStore::for_directory(directory);
        let mut manager = store.load().unwrap();
        manager.profiles[0].name = "Retained Robin".into();
        manager.default_profiles = false;
        let identity = manager.profiles[0].id;
        store.save(&manager).unwrap();
        fs::write(
            dir.path().join(".robin-user-store-staging-abandoned"),
            b"{partial",
        )
        .unwrap();
        let restarted = PlayerProfileStore::for_directory(directory).load().unwrap();
        assert_eq!(restarted.profiles[0].name, "Retained Robin");
        assert_eq!(restarted.profiles[0].id, identity);
        assert!(!restarted.default_profiles);
        store.save(&restarted).unwrap();
    }
    #[test]
    fn load_creates_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PlayerProfileStore::for_directory(dir.path().to_str().unwrap())
            .load()
            .unwrap();

        assert_eq!(mgr.profile_count(), 1);
        assert_eq!(mgr.profiles[0].name, "Robin");
        assert_eq!(mgr.active_index, Some(0));
        assert!(mgr.default_profiles);

        // File should have been written.
        assert!(dir.path().join("profiles.json").exists());
    }

    #[test]
    fn load_roundtrip_via_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap();

        // Create and save.
        {
            let mut mgr = PlayerProfileManager::new(dir_str.into());
            mgr.create_profile("Alice".into(), DifficultyLevel::Hard);
            mgr.set_active(0);
            PlayerProfileStore::for_directory(dir_str)
                .save(&mgr)
                .unwrap();
        }

        // Load back.
        let mgr = PlayerProfileStore::for_directory(dir_str).load().unwrap();
        assert_eq!(mgr.profile_count(), 1);
        assert_eq!(mgr.profiles[0].name, "Alice");
        assert_eq!(mgr.profiles[0].difficulty, DifficultyLevel::Hard);
        assert_eq!(mgr.active_index, Some(0));
        assert!(mgr.profiles[0].campaign_history.attempts().is_empty());
    }

    #[test]
    fn load_rejects_aggregate_only_rust_profile() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap();
        let mut mgr = PlayerProfileManager::new(dir_str.into());
        let idx = mgr.create_profile("Legacy Robin".into(), DifficultyLevel::Medium);
        mgr.profiles[idx].score = 42;
        mgr.profiles[idx].play_time = 99;
        let mut document = serde_json::to_value(&mgr).unwrap();
        document["profiles"][idx]
            .as_object_mut()
            .unwrap()
            .remove("campaign_history");
        fs::create_dir_all(dir_str).unwrap();
        fs::write(
            dir.path().join("profiles.json"),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();

        let error = PlayerProfileStore::for_directory(dir_str)
            .load()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn archive_directory_cannot_redirect_selected_store() {
        let selected = tempfile::tempdir().unwrap();
        let redirected = tempfile::tempdir().unwrap();
        let store = PlayerProfileStore::for_directory(selected.path().to_str().unwrap());
        let mut manager = store.load().unwrap();
        manager.save_directory = redirected.path().to_str().unwrap().into();
        let serialized = serde_json::to_string(&manager).unwrap();
        fs::write(selected.path().join("profiles.json"), &serialized).unwrap();
        assert_eq!(
            store.save(&manager).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        let mut loaded = store.load().unwrap();
        assert_eq!(loaded.save_directory, selected.path().to_str().unwrap());
        loaded.profiles[0].name = "selected".into();
        store.save(&loaded).unwrap();
        assert!(!redirected.path().join("profiles.json").exists());
        assert_eq!(store.load().unwrap().profiles[0].name, "selected");
    }

    #[test]
    fn corrupt_native_archive_is_not_overwritten_with_defaults() {
        let selected = tempfile::tempdir().unwrap();
        let store = PlayerProfileStore::for_directory(selected.path().to_str().unwrap());
        for corrupt in ["not JSON", "{}"] {
            fs::write(selected.path().join("profiles.json"), corrupt).unwrap();
            assert_eq!(
                store.load().unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                fs::read_to_string(selected.path().join("profiles.json")).unwrap(),
                corrupt
            );
        }
        let mut invalid = PlayerProfileManager::new(selected.path().to_str().unwrap().into());
        invalid.create_profile("Robin".into(), DifficultyLevel::Medium);
        invalid.active_index = Some(99);
        // Seed corruption directly: the public writer must reject it.
        fs::write(
            selected.path().join("profiles.json"),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        assert_eq!(
            store.load().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn invalid_save_preserves_the_last_valid_archive() {
        let dir = tempfile::tempdir().unwrap();
        let store = PlayerProfileStore::for_directory(dir.path().to_str().unwrap());
        let valid = store.load().unwrap();
        let path = dir.path().join("profiles.json");
        let original = fs::read(&path).unwrap();
        for invalid_kind in 0..6 {
            let mut invalid = valid.clone();
            match invalid_kind {
                0 => invalid.profiles.clear(),
                1 => invalid.active_index = None,
                2 => invalid.active_index = Some(99),
                3 => invalid.profiles[0].active = false,
                4 => invalid.profiles[0].name.clear(),
                5 => invalid.profiles.push(invalid.profiles[0].clone()),
                _ => unreachable!(),
            }
            assert_eq!(
                store.save(&invalid).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        assert_eq!(
            serde_json::to_value(store.load().unwrap()).unwrap(),
            serde_json::to_value(valid).unwrap()
        );
    }

    #[test]
    fn pure_deletion_and_host_save_cleanup_are_separate() {
        let selected = tempfile::tempdir().unwrap();
        let store = PlayerProfileStore::for_directory(selected.path().to_str().unwrap());
        let mut manager = store.load().unwrap();
        let id = manager.profiles[0].id;
        let save = selected
            .path()
            .join(robin_engine::player_profile::profile_save_subdirectory(id));
        fs::create_dir(&save).unwrap();
        fs::write(save.join("save.json"), "fixture").unwrap();
        manager.delete_profile(0);
        assert!(save.exists());
        store.quarantine_profile_saves(id).unwrap();
        assert!(!save.exists());
        assert_eq!(
            fs::read(selected.path().join(".deleted-Profile_000/save.json")).unwrap(),
            b"fixture"
        );
        assert!(selected.path().join("profiles.json").exists());
    }

    #[test]
    fn browser_archive_roundtrip_rejects_corruption_and_wrong_versions() {
        let mut manager = PlayerProfileManager::new("legacy".into());
        manager.create_profile("Robin".into(), DifficultyLevel::Medium);
        manager.set_active(0);
        let encoded = encode_profile_archive(&manager).unwrap();
        let (decoded, schema_version) = decode_profile_archive(&encoded, "selected").unwrap();
        assert_eq!(schema_version, 2); // sealed envelope schema
        assert_eq!(decoded.save_directory, "selected");
        assert_eq!(decoded.profiles[0].name, "Robin");
        let bare = serde_json::to_string(&manager).unwrap();
        let (bare_decoded, bare_schema_version) =
            decode_profile_archive(&bare, "selected").unwrap();
        assert_eq!(bare_schema_version, 1); // bare pre-envelope schema
        assert_eq!(bare_decoded.profiles[0].name, "Robin");
        let mut document: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        document["schema_version"] = 999.into();
        assert!(decode_profile_archive(&document.to_string(), "selected").is_err());
        document["schema_version"] = PROFILE_ARCHIVE_SCHEMA_VERSION.into();
        document["sha256"] = "0".repeat(64).into();
        assert!(decode_profile_archive(&document.to_string(), "selected").is_err());
        document["sha256"] =
            serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["sha256"].clone();
        document["manager"]["active_index"] = 99.into();
        assert!(decode_profile_archive(&document.to_string(), "selected").is_err());
        document["manager"]["active_index"] = 0.into();
        document["manager"]["profiles"][0]
            .as_object_mut()
            .unwrap()
            .remove("campaign_history");
        assert!(decode_profile_archive(&document.to_string(), "selected").is_err());
        assert!(decode_profile_archive("not JSON", "selected").is_err());
        assert!(
            decode_profile_archive(
                &"x".repeat(crate::persistence_input::PROFILE_ARCHIVE_BYTES + 1),
                "selected"
            )
            .is_err()
        );
    }

    #[test]
    fn native_profile_archive_is_bounded() {
        let oversized = vec![b'x'; crate::persistence_input::PROFILE_ARCHIVE_BYTES + 1];
        let error = decode_native_archive(oversized.as_slice(), "selected").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(matches!(
            error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<ProfileArchiveError>()),
            Some(ProfileArchiveError::TooLarge { .. })
        ));
    }

    #[test]
    fn native_profile_archive_rejects_an_unknown_envelope_field() {
        let mut manager = PlayerProfileManager::new("obsolete".into());
        manager.create_profile("Robin".into(), DifficultyLevel::Medium);
        manager.set_active(0);
        let mut document: serde_json::Value =
            serde_json::from_str(&encode_profile_archive(&manager).unwrap()).unwrap();
        document["extra"] = true.into();
        let error = decode_native_archive(document.to_string().as_bytes(), "selected").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn native_profile_archive_rejects_an_unsupported_schema() {
        let mut manager = PlayerProfileManager::new("obsolete".into());
        manager.create_profile("Robin".into(), DifficultyLevel::Medium);
        manager.set_active(0);
        let mut document: serde_json::Value =
            serde_json::from_str(&encode_profile_archive(&manager).unwrap()).unwrap();
        document["schema_version"] = 999.into();
        let error = decode_native_archive(document.to_string().as_bytes(), "selected").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("unsupported"), "{error}");
    }

    #[test]
    fn native_profile_publication_writes_the_shared_envelope() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        PlayerProfileStore::for_directory(root).load().unwrap();
        let document: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.path().join("profiles.json")).unwrap())
                .unwrap();
        assert_eq!(
            document["schema_version"],
            serde_json::json!(PROFILE_ARCHIVE_SCHEMA_VERSION)
        );
        assert!(
            document["sha256"]
                .as_str()
                .is_some_and(|sha| sha.len() == 64)
        );
        assert!(document["manager"].is_object());
    }

    #[test]
    fn pre_envelope_profile_archive_still_loads() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let mut manager = PlayerProfileManager::new("obsolete".into());
        manager.create_profile("Robin".into(), DifficultyLevel::Medium);
        manager.set_active(0);
        manager.validate_archive().unwrap();
        fs::write(
            directory.path().join("profiles.json"),
            serde_json::to_vec(&manager).unwrap(),
        )
        .unwrap();
        let loaded = PlayerProfileStore::for_directory(root).load().unwrap();
        assert_eq!(loaded.save_directory, root);
        assert_eq!(loaded.profiles[0].name, "Robin");
    }
}

/// The browser save directory is a label, not a path: the profile archive,
/// key configs and saves live in page storage keyed by this string, and
/// `PlayerProfileManager::save_directory` records it for wire compatibility.
#[cfg(any(test, target_arch = "wasm32"))]
pub const BROWSER_SAVE_DIRECTORY: &str = "browser-save";

/// Schema version of the one profile archive envelope, shared by both
/// platforms. Schema 2 seals the manager with a sha256 over its exact
/// serialized bytes; a schema-1 envelope is no longer accepted.
pub(crate) const PROFILE_ARCHIVE_SCHEMA_VERSION: u32 = 2;

/// Bare pre-envelope documents carry no `schema_version` and are admitted
/// as implicit schema 1.
pub(crate) const PROFILE_ARCHIVE_PRE_ENVELOPE_SCHEMA_VERSION: u32 = 1;

/// One envelope for the profile archive on every platform.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileArchiveEnvelope<'a> {
    schema_version: u32,
    sha256: String,
    #[serde(borrow)]
    manager: &'a serde_json::value::RawValue,
}

/// Why one profile archive was refused before it was trusted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProfileArchiveError {
    #[error("player-profile archive is {actual} bytes; limit is {limit}")]
    TooLarge { actual: usize, limit: usize },
    #[error("unsupported player-profile schema {version}; expected {expected}")]
    UnsupportedSchema { version: u32, expected: u32 },
    #[error("player-profile archive is malformed: {0}")]
    Malformed(#[from] serde_json::Error),
}

impl From<ProfileArchiveError> for std::io::Error {
    fn from(error: ProfileArchiveError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidData, error)
    }
}

/// Encode the one archive document, refusing it before publication when it
/// exceeds the shared limit.
pub(crate) fn encode_profile_archive(manager: &PlayerProfileManager) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};

    manager
        .validate_archive()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let manager_json = serde_json::to_string(manager).map_err(ProfileArchiveError::Malformed)?;
    let manager_raw = serde_json::value::RawValue::from_string(manager_json)
        .map_err(ProfileArchiveError::Malformed)?;
    let sha256 = hex::encode(Sha256::digest(manager_raw.get().as_bytes()));
    let serialized = serde_json::to_string(&ProfileArchiveEnvelope {
        schema_version: PROFILE_ARCHIVE_SCHEMA_VERSION,
        sha256,
        manager: &manager_raw,
    })
    .map_err(|error| std::io::Error::other(ProfileArchiveError::Malformed(error)))?;
    if serialized.len() > crate::persistence_input::PROFILE_ARCHIVE_BYTES {
        return Err(ProfileArchiveError::TooLarge {
            actual: serialized.len(),
            limit: crate::persistence_input::PROFILE_ARCHIVE_BYTES,
        }
        .into());
    }
    Ok(serialized)
}

/// Whether the top-level document carries the envelope's `manager` field.
///
/// A bare manager is the pre-envelope document and reads as implicit schema 1;
/// the shape is decided explicitly instead of by a failed parse.
fn archive_has_manager_field(serialized: &str) -> Result<bool, serde_json::Error> {
    struct ManagerProbe;

    impl<'de> serde::de::Visitor<'de> for ManagerProbe {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a player-profile archive")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut has_manager = false;
            while let Some(key) = map.next_key::<String>()? {
                if key == "manager" {
                    has_manager = true;
                }
                map.next_value::<serde::de::IgnoredAny>()?;
            }
            Ok(has_manager)
        }
    }

    serde_json::Deserializer::from_str(serialized).deserialize_map(ManagerProbe)
}

/// Decode one archive document: the shared envelope, or the bare
/// pre-envelope manager. Then validate it and bind the selected directory.
/// Returns the schema version admitted under.
pub(crate) fn decode_profile_archive(
    serialized: &str,
    directory: &str,
) -> std::io::Result<(PlayerProfileManager, u32)> {
    if serialized.len() > crate::persistence_input::PROFILE_ARCHIVE_BYTES {
        return Err(ProfileArchiveError::TooLarge {
            actual: serialized.len(),
            limit: crate::persistence_input::PROFILE_ARCHIVE_BYTES,
        }
        .into());
    }
    let (manager, schema_version) = if archive_has_manager_field(serialized)
        .map_err(ProfileArchiveError::Malformed)?
    {
        let envelope: ProfileArchiveEnvelope<'_> =
            serde_json::from_str(serialized).map_err(ProfileArchiveError::Malformed)?;
        if envelope.schema_version != PROFILE_ARCHIVE_SCHEMA_VERSION {
            return Err(ProfileArchiveError::UnsupportedSchema {
                version: envelope.schema_version,
                expected: PROFILE_ARCHIVE_SCHEMA_VERSION,
            }
            .into());
        }
        crate::persistence_input::validate_sha256_text("player-profile archive", &envelope.sha256)?;
        crate::persistence_input::verify_sha256(
            "player-profile archive",
            &envelope.sha256,
            envelope.manager.get().as_bytes(),
        )?;
        let manager =
            serde_json::from_str(envelope.manager.get()).map_err(ProfileArchiveError::Malformed)?;
        (manager, envelope.schema_version)
    } else {
        let manager: PlayerProfileManager =
            serde_json::from_str(serialized).map_err(ProfileArchiveError::Malformed)?;
        (manager, PROFILE_ARCHIVE_PRE_ENVELOPE_SCHEMA_VERSION)
    };
    Ok((finish_loading_archive(manager, directory)?, schema_version))
}
