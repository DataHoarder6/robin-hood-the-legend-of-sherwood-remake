use super::*;
use std::io::Write;

#[test]
fn every_publication_stage_reports_visibility_and_allows_retry() {
    for stage in [
        PublicationStage::Prepare,
        PublicationStage::Write,
        PublicationStage::SyncFile,
        PublicationStage::Replace,
        PublicationStage::SyncDirectory,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.json");
        write_json(&path, &"old").unwrap();
        let error = publish(
            &path,
            PublicationOptions {
                mode: PublicationMode::Replace,
                ..Default::default()
            },
            |file| file.write_all(b"\"new\""),
            |current| {
                if current == stage {
                    Err(io::Error::other("injected failure"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        let outcome = error
            .get_ref()
            .unwrap()
            .downcast_ref::<PublicationFailure>()
            .unwrap();
        assert_eq!(outcome.stage, stage);
        let visible: String = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(visible, if outcome.published() { "new" } else { "old" });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        write_json(&path, &"new").unwrap();
        assert_eq!(
            serde_json::from_slice::<String>(&fs::read(path).unwrap()).unwrap(),
            "new"
        );
    }
}

#[test]
fn create_new_publication_failures_preserve_visibility_and_competing_files() {
    for stage in [
        PublicationStage::Prepare,
        PublicationStage::Write,
        PublicationStage::SyncFile,
        PublicationStage::Replace,
        PublicationStage::SyncDirectory,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.rhrec");
        let error = publish(
            &path,
            PublicationOptions {
                mode: PublicationMode::CreateNew,
                ..Default::default()
            },
            |file| file.write_all(b"complete"),
            |current| {
                if current == stage {
                    Err(io::Error::other("injected failure"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        let published = error
            .get_ref()
            .unwrap()
            .downcast_ref::<PublicationFailure>()
            .unwrap()
            .published();
        assert_eq!(path.exists(), published);
        if published {
            assert_eq!(fs::read(&path).unwrap(), b"complete");
        } else {
            write_new_bytes(&path, b"retry").unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"retry");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.rhrec");
    let error = publish(
        &path,
        PublicationOptions {
            mode: PublicationMode::CreateNew,
            ..Default::default()
        },
        |file| file.write_all(b"ours"),
        |stage| {
            if stage == PublicationStage::Replace {
                fs::write(&path, b"concurrent winner")?;
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), b"concurrent winner");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn partial_create_new_write_does_not_poison_the_final_filename() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.rhrec");
    let error = publish(
        &path,
        PublicationOptions {
            mode: PublicationMode::CreateNew,
            ..Default::default()
        },
        |file| {
            file.write_all(b"partial")?;
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected disk full",
            ))
        },
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert!(!path.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    write_new_bytes(&path, b"complete retry").unwrap();
    assert_eq!(fs::read(path).unwrap(), b"complete retry");
}

#[test]
fn encoded_bytes_are_preserved_and_failed_replacement_cleans_staging() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("datadir.txt");
    write_bytes(&path, b"old\n").unwrap();
    write_bytes(&path, b"/game/data\n").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"/game/data\n");
    let blocked = dir.path().join("directory");
    fs::create_dir(&blocked).unwrap();
    let error = write_bytes(&blocked, b"must not replace directory").unwrap_err();
    let failure = error
        .get_ref()
        .unwrap()
        .downcast_ref::<PublicationFailure>()
        .unwrap();
    assert_eq!(failure.stage, PublicationStage::Replace);
    assert!(!failure.published());
    assert!(blocked.is_dir());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn partial_write_preserves_live_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.json");
    write_json(&path, &"old").unwrap();
    let error = publish(
        &path,
        PublicationOptions {
            mode: PublicationMode::Replace,
            ..Default::default()
        },
        |file| {
            file.write_all(b"{partial")?;
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected disk full",
            ))
        },
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!(fs::read(&path).unwrap(), b"\"old\"");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn serialization_failure_preserves_live_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.json");
    write_json(&path, &"old").unwrap();
    // JSON cannot encode a compound map key. The map serializer has already
    // started the staged object when it discovers the unsupported key.
    let invalid = std::collections::BTreeMap::from([((1, 2), "value")]);
    let error = write_json(&path, &invalid).unwrap_err();
    assert!(
        !error
            .get_ref()
            .unwrap()
            .downcast_ref::<PublicationFailure>()
            .unwrap()
            .published()
    );
    assert_eq!(fs::read(&path).unwrap(), b"\"old\"");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn private_publication_keeps_owner_only_bits_and_the_requested_staging_name() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.json");
    fs::write(&path, b"old").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let mut staged_names = Vec::new();
    publish_reader(
        &path,
        PublicationOptions {
            mode: PublicationMode::Replace,
            staging_prefix: ".private-",
            staging_suffix: ".json.tmp",
            private: true,
        },
        &b"new"[..],
        |stage| {
            if stage == PublicationStage::Replace {
                staged_names = fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .filter(|name| name != "private.json")
                    .collect();
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(staged_names.len(), 1, "{staged_names:?}");
    assert!(
        staged_names[0].starts_with(".private-") && staged_names[0].ends_with(".json.tmp"),
        "{staged_names:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn abandoned_staging_file_does_not_replace_live_archive_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.json");
    write_json(&path, &"old").unwrap();
    fs::write(
        dir.path().join(".robin-user-store-staging-abandoned"),
        b"{partial",
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<String>(&fs::read(&path).unwrap()).unwrap(),
        "old"
    );
    write_json(&path, &"new").unwrap();
    assert_eq!(
        serde_json::from_slice::<String>(&fs::read(&path).unwrap()).unwrap(),
        "new"
    );
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
#[test]
fn newly_created_ancestors_are_synced_shallowest_first_starting_at_anchor() {
    use std::cell::RefCell;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/c/archive.json");
    let synced = RefCell::new(Vec::new());
    // Record each synced directory, then really fsync it: a sync of a
    // directory that does not exist yet would fail here.
    let sync = |d: &Path| {
        synced.borrow_mut().push(d.to_path_buf());
        sync_directory(d)
    };
    create_and_sync_ancestors(path.parent().unwrap(), &sync).unwrap();
    assert_eq!(
        synced.borrow().as_slice(),
        [
            dir.path().to_path_buf(),
            dir.path().join("a"),
            dir.path().join("a/b")
        ],
        "the owner of every newly created entry is fsynced, shallowest          first, starting at the pre-existing anchor; the deepest new          directory is synced by the rename stage"
    );
    // Nothing is missing on a second pass: nothing is synced again.
    create_and_sync_ancestors(path.parent().unwrap(), &sync).unwrap();
    assert_eq!(synced.borrow().len(), 3);
    write_json(&path, &"new").unwrap();
    assert_eq!(
        serde_json::from_slice::<String>(&fs::read(&path).unwrap()).unwrap(),
        "new"
    );
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
#[test]
fn ancestor_sync_failure_stops_the_chain_before_deeper_creation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/archive.json");
    let error = create_and_sync_ancestors(path.parent().unwrap(), |d: &Path| {
        if d == dir.path() {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "injected fsync failure",
            ))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    let failed = failure(PublicationStage::Prepare, error);
    let outcome = failed
        .get_ref()
        .unwrap()
        .downcast_ref::<PublicationFailure>()
        .unwrap();
    assert_eq!(outcome.stage, PublicationStage::Prepare);
    assert!(!outcome.published());
    assert!(
        dir.path().join("a").is_dir(),
        "level a was created before its owner sync failed"
    );
    assert!(
        !dir.path().join("a/b").exists(),
        "the chain stops at the failed level; nothing is published"
    );
}

#[test]
fn prepare_veto_into_missing_ancestors_creates_nothing_and_retry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/archive.json");
    let error = publish(
        &path,
        PublicationOptions::default(),
        |file| file.write_all(b"new"),
        |stage| {
            if stage == PublicationStage::Prepare {
                Err(io::Error::other("injected prepare failure"))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    let outcome = error
        .get_ref()
        .unwrap()
        .downcast_ref::<PublicationFailure>()
        .unwrap();
    assert_eq!(outcome.stage, PublicationStage::Prepare);
    assert!(!outcome.published());
    assert!(
        !dir.path().join("a").exists(),
        "the Prepare veto runs before any ancestor is created"
    );
    write_bytes(&path, b"retry").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"retry");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}
