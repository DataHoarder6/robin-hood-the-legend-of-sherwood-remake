//! Rebuild and read-only admission of the save metadata caches.
//!
//! A cache file is derived data: a corrupt, unreadable or future-version one
//! must never hide intact payloads, and a rebuild must never overwrite a
//! payload it could not decode.
use super::*;
use crate::save_file::{SaveHeader, SaveProvenance};
use crate::savegame::autosave_store::{
    AUTOSAVE_MANIFEST_FILE, AUTOSAVE_MANIFEST_VERSION, AutosaveManifest,
};

fn header(mission_id: u32, timestamp: u64, label: &str) -> SaveHeader {
    let mut header = SaveHeader::new(
        mission_id,
        robin_engine::mission_assets::MissionAssetDescriptor::built_in(
            "Mission_1",
            "Map_1",
            "Map_1",
        )
        .unwrap(),
        label.to_owned(),
        SaveProvenance::new(format!("Mission {mission_id}"), 7, "Alice".into()).unwrap(),
    )
    .unwrap();
    header.timestamp_unix = timestamp;
    header
}

fn write_payload_header(root: &Path, filename: &str, header: &SaveHeader) {
    std::fs::write(
        root.join(format!("{filename}.json")),
        serde_json::to_vec(&serde_json::json!({ "header": header })).unwrap(),
    )
    .unwrap();
}

fn quarantined(root: &Path, live_name: &str) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&format!(".quarantined-{live_name}-")))
        })
        .collect()
}

#[test]
fn corrupt_index_still_lists_payload_headers() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_str().unwrap();
    let first = header(1, 100, "First");
    let second = header(3, 200, "Second");
    write_payload_header(root.path(), "Savegame_000", &first);
    write_payload_header(root.path(), "Savegame_001", &second);
    std::fs::write(root.path().join("saves.json"), b"broken").unwrap();

    let manager = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(manager.count(), 2);
    for (slot, header) in manager.saves().zip([&first, &second]) {
        assert_eq!(slot.mission_id, header.mission_id);
        assert_eq!(slot.timestamp, header.timestamp_unix.to_string());
        assert_eq!(slot.mission_name, header.provenance.mission_name);
        assert_eq!(
            slot.player_profile_id,
            Some(header.provenance.player_profile_id)
        );
        assert_eq!(slot.player_name, header.provenance.player_name);
        assert!(slot.campaign_progress.is_none());
    }
    let index: SaveIndex =
        serde_json::from_slice(&std::fs::read(root.path().join("saves.json")).unwrap()).unwrap();
    assert_eq!(index.version, SAVE_INDEX_VERSION);
    assert_eq!(index.saves.len(), 2);
    let quarantine = quarantined(root.path(), "saves.json");
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), b"broken");
}

#[test]
fn newer_index_is_quarantined_and_rebuilt() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_str().unwrap();
    let header = header(1, 100, "Only");
    write_payload_header(root.path(), "Savegame_000", &header);
    let newer = serde_json::to_vec(&serde_json::json!({
        "version": SAVE_INDEX_VERSION + 1,
        "saves": [],
        "next_id": 0,
        "save_directory": directory,
    }))
    .unwrap();
    std::fs::write(root.path().join("saves.json"), &newer).unwrap();

    let manager = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(manager.count(), 1);
    let quarantine = quarantined(root.path(), "saves.json");
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), newer);
    let live: SaveIndex =
        serde_json::from_slice(&std::fs::read(root.path().join("saves.json")).unwrap()).unwrap();
    assert_eq!(live.version, SAVE_INDEX_VERSION);
    assert_eq!(live.saves.len(), 1);
}

#[test]
fn oversize_index_is_stream_quarantined_and_rebuilt() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_str().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Only"));
    let oversize = vec![b'x'; crate::persistence_input::SAVE_INDEX_BYTES + 1];
    std::fs::write(root.path().join("saves.json"), &oversize).unwrap();

    let manager = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(manager.count(), 1);
    let quarantine = quarantined(root.path(), "saves.json");
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), oversize);
    let live: SaveIndex =
        serde_json::from_slice(&std::fs::read(root.path().join("saves.json")).unwrap()).unwrap();
    assert_eq!(live.version, SAVE_INDEX_VERSION);
    assert_eq!(live.saves.len(), 1);
}

#[test]
fn unversioned_index_is_quarantined_and_rebuilt() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_str().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Only"));
    let unversioned = br#"{"saves":[],"next_id":0}"#;
    std::fs::write(root.path().join("saves.json"), unversioned).unwrap();

    let manager = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(manager.count(), 1);
    let quarantine = quarantined(root.path(), "saves.json");
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), unversioned);
}

#[test]
fn rebuilt_index_reopens_and_republishes() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_str().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Only"));
    std::fs::write(root.path().join("saves.json"), b"broken").unwrap();
    let manager = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(manager.count(), 1);
    drop(manager);

    let reopened = SaveGameManager::load_index(directory).unwrap();
    assert_eq!(reopened.count(), 1);
    // Header-only metadata has no campaign summary but is still publishable.
    reopened.save_index().unwrap();
    let live: SaveIndex =
        serde_json::from_slice(&std::fs::read(root.path().join("saves.json")).unwrap()).unwrap();
    assert_eq!(live.version, SAVE_INDEX_VERSION);
    assert_eq!(live.saves.len(), 1);
}

#[test]
fn rebuilt_index_allocates_past_scanned_names() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Low"));
    write_payload_header(root.path(), "Savegame_007", &header(1, 200, "High"));
    std::fs::write(root.path().join("saves.json"), b"broken").unwrap();

    let mut manager = SaveGameManager::load_index(root.path().to_str().unwrap()).unwrap();
    let slot = manager.create("New".into(), 1);
    assert_eq!(manager.slot_name(slot).unwrap().as_str(), "Savegame_008");
}

#[test]
fn index_with_undecodable_payload_is_not_overwritten() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Good"));
    std::fs::write(root.path().join("Savegame_001.json"), b"not a save").unwrap();
    std::fs::write(root.path().join("saves.json"), b"broken-index").unwrap();

    let error = SaveGameManager::load_index(root.path().to_str().unwrap()).unwrap_err();
    assert!(error.contains("Savegame_001.json"), "{error}");
    assert_eq!(
        std::fs::read(root.path().join("saves.json")).unwrap(),
        b"broken-index"
    );
    assert_eq!(
        std::fs::read(root.path().join("Savegame_001.json")).unwrap(),
        b"not a save"
    );
    assert!(root.path().join("Savegame_000.json").exists());
}

#[test]
fn unreadable_index_opens_read_only_without_moving_files() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Only"));
    let index = root.path().join("saves.json");
    std::fs::create_dir(&index).unwrap();
    std::fs::write(index.join("sentinel"), b"keep").unwrap();

    let mut manager =
        SaveGameManager::open_read_only(root.path().to_str().unwrap(), "test read-only reason")
            .unwrap();
    assert_eq!(manager.count(), 1);
    assert!(manager.save_index().unwrap_err().contains("read-only"));
    assert!(
        manager
            .remove(0)
            .unwrap_err()
            .to_string()
            .contains("read-only")
    );
    assert!(index.is_dir());
    assert_eq!(std::fs::read(index.join("sentinel")).unwrap(), b"keep");
    assert!(quarantined(root.path(), "saves.json").is_empty());
}

#[test]
fn read_only_store_refuses_writes_before_touching_payloads() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "First"));
    write_payload_header(root.path(), "Savegame_001", &header(1, 200, "Second"));
    // A missing index keeps the orphan policy (nothing is adopted), so an
    // unusable index is what brings the decodable payloads into read-only view.
    std::fs::write(root.path().join("saves.json"), b"corrupt").unwrap();
    let mut manager =
        SaveGameManager::open_read_only(root.path().to_str().unwrap(), "test read-only reason")
            .unwrap();
    assert_eq!(manager.count(), 2);
    let payloads: Vec<_> = (0..2)
        .map(|index| std::fs::read(manager.save_path(index)).unwrap())
        .collect();

    assert!(manager.save_index().unwrap_err().contains("read-only"));
    assert!(
        manager
            .remove(0)
            .unwrap_err()
            .to_string()
            .contains("read-only")
    );
    assert!(manager.copy_files(0, 1).unwrap_err().contains("read-only"));
    let (engine, _assets, profiles, mut host) = fresh_save_session("Read-only write gate");
    let game = game_for_save(&profiles, 17);
    assert!(
        manager
            .write_save_from_engine(&mut host, &game, 0, &engine, 17, Some(&profiles), None)
            .unwrap_err()
            .to_string()
            .contains("read-only")
    );

    for index in 0..2 {
        assert_eq!(
            std::fs::read(manager.save_path(index)).unwrap(),
            payloads[index]
        );
    }
    assert!(!root.path().join("owned-save-recovery.json").exists());
    assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".robin-atomic-staging-"))
    }));
}

#[test]
fn open_for_context_survives_a_corrupt_index() {
    let (_engine, _assets, _profiles, host) = fresh_save_session("Corrupt index open");
    let directory = host
        .application_context()
        .active_profile_save_directory()
        .unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    write_payload_header(&directory, "Savegame_000", &header(1, 100, "Only"));
    std::fs::write(directory.join("saves.json"), b"broken").unwrap();

    let manager = SaveGameManager::open_for_context(host.application_context()).unwrap();
    assert_eq!(manager.count(), 1);
}

#[test]
fn corrupt_autosave_manifest_is_rebuilt_from_payloads() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Older"));
    write_payload_header(root.path(), "Autosave_200_0000", &header(1, 200, "Newer"));
    std::fs::write(root.path().join(AUTOSAVE_MANIFEST_FILE), b"junk").unwrap();

    let mut manager = SaveGameManager::new(root.path().to_str().unwrap().into());
    manager.load_autosaves().unwrap();
    assert_eq!(manager.saves().filter(|save| save.is_autosave()).count(), 2);
    let manifest: AutosaveManifest =
        serde_json::from_slice(&std::fs::read(root.path().join(AUTOSAVE_MANIFEST_FILE)).unwrap())
            .unwrap();
    assert_eq!(manifest.version, AUTOSAVE_MANIFEST_VERSION);
    assert_eq!(manifest.saves.len(), 2);
    // The manifest is oldest-first so later generations append and evict.
    assert_eq!(manifest.saves[0].filename, "Autosave_100_0000");
    assert_eq!(manifest.saves[1].filename, "Autosave_200_0000");
    let quarantine = quarantined(root.path(), AUTOSAVE_MANIFEST_FILE);
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), b"junk");
    assert!(root.path().join("Autosave_100_0000.json").exists());
    assert!(root.path().join("Autosave_200_0000.json").exists());
}

#[test]
fn newer_autosave_manifest_is_quarantined_and_rebuilt() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Only"));
    let newer = serde_json::to_vec(&AutosaveManifest {
        version: AUTOSAVE_MANIFEST_VERSION + 1,
        saves: Vec::new(),
    })
    .unwrap();
    std::fs::write(root.path().join(AUTOSAVE_MANIFEST_FILE), &newer).unwrap();

    let mut manager = SaveGameManager::new(root.path().to_str().unwrap().into());
    manager.load_autosaves().unwrap();
    let manifest: AutosaveManifest =
        serde_json::from_slice(&std::fs::read(root.path().join(AUTOSAVE_MANIFEST_FILE)).unwrap())
            .unwrap();
    assert_eq!(manifest.version, AUTOSAVE_MANIFEST_VERSION);
    assert_eq!(manifest.saves.len(), 1);
    let quarantine = quarantined(root.path(), AUTOSAVE_MANIFEST_FILE);
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), newer);
}

#[test]
fn oversize_autosave_manifest_is_stream_quarantined_and_rebuilt() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Older"));
    write_payload_header(root.path(), "Autosave_200_0000", &header(1, 200, "Newer"));
    let oversize = vec![b'x'; crate::persistence_input::AUTOSAVE_MANIFEST_BYTES + 1];
    std::fs::write(root.path().join(AUTOSAVE_MANIFEST_FILE), &oversize).unwrap();

    let mut manager = SaveGameManager::new(root.path().to_str().unwrap().into());
    manager.load_autosaves().unwrap();
    assert_eq!(manager.saves().filter(|save| save.is_autosave()).count(), 2);
    let quarantine = quarantined(root.path(), AUTOSAVE_MANIFEST_FILE);
    assert_eq!(quarantine.len(), 1);
    assert_eq!(std::fs::read(&quarantine[0]).unwrap(), oversize);
    let manifest: AutosaveManifest =
        serde_json::from_slice(&std::fs::read(root.path().join(AUTOSAVE_MANIFEST_FILE)).unwrap())
            .unwrap();
    assert_eq!(manifest.version, AUTOSAVE_MANIFEST_VERSION);
    assert_eq!(manifest.saves.len(), 2);
    assert_eq!(manifest.saves[0].filename, "Autosave_100_0000");
    assert_eq!(manifest.saves[1].filename, "Autosave_200_0000");
}

#[test]
fn rebuilt_manual_index_does_not_collect_autosave_payloads() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Manual"));
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Auto"));
    std::fs::write(root.path().join("saves.json"), b"broken").unwrap();

    // The rebuilt manual index holds no autosave rows; a missing autosave
    // manifest must not turn that into "collect every autosave payload".
    let mut manager = SaveGameManager::load_index(root.path().to_str().unwrap()).unwrap();
    manager.load_autosaves().unwrap();
    assert!(root.path().join("Autosave_100_0000.json").exists());
    assert!(
        manager
            .saves()
            .any(|save| save.filename == "Autosave_100_0000")
    );
}

#[test]
fn missing_autosave_manifest_adopts_existing_payloads() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Auto"));

    let mut manager = SaveGameManager::new(root.path().to_str().unwrap().into());
    manager.load_autosaves().unwrap();
    assert!(root.path().join("Autosave_100_0000.json").exists());
    let manifest: AutosaveManifest =
        serde_json::from_slice(&std::fs::read(root.path().join(AUTOSAVE_MANIFEST_FILE)).unwrap())
            .unwrap();
    assert_eq!(manifest.saves.len(), 1);
    assert_eq!(manifest.saves[0].filename, "Autosave_100_0000");
}

#[test]
fn read_only_applies_receipts_in_memory_without_retiring_them() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Savegame_000", &header(1, 100, "Manual"));
    write_payload_header(root.path(), "QuickSave", &header(1, 200, "Quick"));
    let quick_bytes = std::fs::read(root.path().join("QuickSave.json")).unwrap();
    let quick = QuickSaveRecovery {
        slots: vec![(
            published_slot("QuickSave"),
            Sha256::digest(&quick_bytes).into(),
        )],
    };
    std::fs::write(
        root.path().join("quick-save-recovery.json"),
        serde_json::to_vec(&quick).unwrap(),
    )
    .unwrap();
    let delete = DeleteRecovery {
        filename: SlotName::new("Savegame_000").unwrap(),
    };
    std::fs::write(
        root.path().join("save-delete-recovery.json"),
        serde_json::to_vec(&delete).unwrap(),
    )
    .unwrap();
    // Undecodable durable intent is skipped, never fatal and never discarded.
    std::fs::write(root.path().join("owned-save-recovery.json"), b"broken").unwrap();
    std::fs::write(root.path().join("saves.json"), b"corrupt").unwrap();

    let manager =
        SaveGameManager::open_read_only(root.path().to_str().unwrap(), "test read-only reason")
            .unwrap();
    assert!(manager.find_by_filename("QuickSave").is_some());
    assert!(manager.find_by_filename("Savegame_000").is_none());
    for file in [
        "quick-save-recovery.json",
        "save-delete-recovery.json",
        "owned-save-recovery.json",
        "Savegame_000.json",
        "QuickSave.json",
    ] {
        assert!(root.path().join(file).exists(), "{file} must be preserved");
    }
}

#[test]
fn autosave_rebuild_preserves_undecodable_payloads() {
    let root = tempfile::tempdir().unwrap();
    write_payload_header(root.path(), "Autosave_100_0000", &header(1, 100, "Valid"));
    std::fs::write(root.path().join("Autosave_2_0000.json"), b"junk").unwrap();
    std::fs::write(root.path().join(AUTOSAVE_MANIFEST_FILE), b"junk-manifest").unwrap();

    let mut manager = SaveGameManager::new(root.path().to_str().unwrap().into());
    let error = manager.load_autosaves().unwrap_err();
    assert!(
        format!("{error:#}").contains("Autosave_2_0000.json"),
        "{error:#}"
    );
    assert!(root.path().join("Autosave_100_0000.json").exists());
    assert!(root.path().join("Autosave_2_0000.json").exists());
    assert_eq!(
        std::fs::read(root.path().join(AUTOSAVE_MANIFEST_FILE)).unwrap(),
        b"junk-manifest"
    );

    let read_only =
        SaveGameManager::open_read_only(root.path().to_str().unwrap(), "test read-only reason")
            .unwrap();
    assert!(
        read_only
            .saves()
            .any(|save| save.filename == "Autosave_100_0000")
    );
    assert!(
        !read_only
            .saves()
            .any(|save| save.filename == "Autosave_2_0000")
    );
    assert!(root.path().join("Autosave_100_0000.json").exists());
    assert!(root.path().join("Autosave_2_0000.json").exists());
}

#[test]
fn missing_save_directory_opens_as_an_empty_store() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("Profile_001");
    let directory_str = directory.to_str().unwrap();
    assert!(!directory.exists());

    // Missing index and manifest over a missing directory: an empty
    // writable store, no error, and the first save creates the directory
    // on publication.
    let mut manager = SaveGameManager::load_index(directory_str).unwrap();
    assert_eq!(manager.count(), 0);
    let mut autosaves = SaveGameManager::new(directory_str.to_owned());
    autosaves.load_autosaves().unwrap();
    assert_eq!(autosaves.count(), 0);
    let read_only =
        SaveGameManager::open_read_only(directory_str, "test read-only reason").unwrap();
    assert_eq!(read_only.count(), 0);
    let slot = manager.create("First save".into(), 7);
    assert!(manager.save_path(slot).starts_with(&directory));
    assert!(!directory.exists());
    manager.save_index().unwrap();
    assert!(directory.join("saves.json").exists());
}
