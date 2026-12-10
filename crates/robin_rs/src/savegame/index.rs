//! `saves.json` index publication/loading, quick-save recovery, filename
//! allocation, and the autosave manifest merge.
//!
//! Both index files are caches over self-describing payloads. An unusable one
//! is quarantined and rebuilt from payload headers; it never locks a player out
//! of intact saves. Durable intent receipts keep their own stricter contract.
use super::cache::{CacheBytes, CacheRead, quarantine_invalid_cache};
use super::*;

/// One directory scan for rebuildable manual slots.
struct SaveScan {
    slots: Vec<SaveGame>,
    /// Files that have a slot-shaped name but could not be decoded. Their
    /// bytes are never touched; a strict caller refuses to publish without them.
    skipped: Vec<(String, String)>,
    next_id: u32,
}

impl SaveScan {
    fn into_manager(
        self,
        save_directory: &str,
        allow_partial: bool,
    ) -> Result<SaveGameManager, String> {
        if !allow_partial && !self.skipped.is_empty() {
            let problems = self
                .skipped
                .iter()
                .map(|(name, error)| format!("{name}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!(
                "cannot rebuild save index; undecodable save payloads: {problems}"
            ));
        }
        for (name, error) in &self.skipped {
            tracing::warn!(
                filename = %name,
                "skipping undecodable save payload during rebuild: {error}"
            );
        }
        let mut manager = SaveGameManager::new(save_directory.to_owned());
        manager.next_id = self.next_id;
        for slot in self.slots {
            manager
                .catalog
                .insert_cached(slot, SlotState::Published)
                .map_err(|error| format!("validate: {error:#}"))?;
        }
        Ok(manager)
    }
}

fn savegame_sequence(filename: &str) -> Option<u32> {
    filename.strip_prefix("Savegame_")?.parse::<u32>().ok()
}

/// A parsed index together with the exact bytes it was read from, so a later
/// semantic rejection can quarantine what was actually parsed.
struct IndexRead {
    index: SaveIndex,
    bytes: Vec<u8>,
}

impl SaveGameManager {
    /// Persist the save manager index itself (the list of saves).
    pub fn save_index(&self) -> Result<(), String> {
        self.require_storage().map_err(|error| error.to_string())?;
        self.require_writable()
            .map_err(|error| format!("{error:#}"))?;
        self.check_operation_error()
            .map_err(|error| format!("{error:#}"))?;
        if self.operations.pending_name().is_some() {
            return Err(
                "save publication still running; finish it before publishing an index".into(),
            );
        }
        match std::fs::symlink_metadata(self.owned_recovery_path()) {
            Ok(_) => {
                return Err(
                    "owned save recovery is pending; reopen before index publication".into(),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("checking owned save recovery: {error}")),
        }
        self.ensure_no_pending_delete()
            .map_err(|error| format!("{error:#}"))?;
        match std::fs::symlink_metadata(self.quick_recovery_path()) {
            Ok(_) => {
                return Err(
                    "quick-save recovery is pending; reopen the store before index writes".into(),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("checking quick-save recovery: {error}")),
        }
        self.publish_index()
    }

    pub(super) fn publish_index(&self) -> Result<(), String> {
        self.require_writable()
            .map_err(|error| format!("{error:#}"))?;
        let index = SaveIndex {
            version: SAVE_INDEX_VERSION,
            saves: self
                .catalog
                .published()
                .map_err(|error| format!("validate: {error:#}"))?,
            next_id: self.next_id,
            save_directory: self.save_directory.clone(),
        };
        persistence::publish_index(&self.save_directory, &index, &self.quick_recovery_path())
    }

    /// Read the index file without trusting it. Raw bytes are kept so an
    /// unusable index can be quarantined exactly as found.
    fn read_index(path: &Path) -> Result<CacheRead<IndexRead>, String> {
        use crate::persistence_input::{PersistenceInputError, SAVE_INDEX_BYTES, read_bounded};

        let bytes = match read_bounded(path, SAVE_INDEX_BYTES, "save index") {
            Ok(bytes) => bytes,
            Err(PersistenceInputError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(CacheRead::Missing);
            }
            Err(PersistenceInputError::TooLarge { .. }) => {
                // Never buffer an oversize index. Its evidence stays at
                // `path` and is quarantined by a bounded streaming copy
                // before anything replaces the file.
                return Ok(CacheRead::Invalid {
                    bytes: CacheBytes::OnDisk,
                    problem: format!(
                        "save index exceeds the {SAVE_INDEX_BYTES}-byte metadata limit"
                    ),
                });
            }
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        match serde_json::from_slice::<SaveIndex>(&bytes) {
            Ok(index) if index.version == SAVE_INDEX_VERSION => {
                Ok(CacheRead::Loaded(IndexRead { index, bytes }))
            }
            Ok(index) => Ok(CacheRead::Invalid {
                bytes: CacheBytes::Retained(bytes),
                problem: format!(
                    "unsupported save index version {} (expected {SAVE_INDEX_VERSION})",
                    index.version
                ),
            }),
            Err(error) => Ok(CacheRead::Invalid {
                bytes: CacheBytes::Retained(bytes),
                problem: format!("parse: {error}"),
            }),
        }
    }

    fn adopt_index(save_directory: &str, index: SaveIndex) -> Result<Self, String> {
        let mut manager = Self::new(save_directory.to_owned());
        manager.next_id = index.next_id;
        for slot in index.saves {
            manager
                .catalog
                .insert_cached(slot, SlotState::Published)
                .map_err(|error| format!("validate: {error:#}"))?;
        }
        Ok(manager)
    }

    /// Enumerate `<save_dir>/*.json` slot payloads and rebuild their metadata
    /// from the self-describing header alone.
    fn scan_manual_slots(save_directory: &str) -> Result<SaveScan, String> {
        let directory = Path::new(save_directory);
        // A fresh profile has no save directory yet: scanning it finds no
        // slots, exactly like a missing index starts empty.
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SaveScan {
                    slots: Vec::new(),
                    skipped: Vec::new(),
                    next_id: 0,
                });
            }
            Err(error) => {
                return Err(format!(
                    "read save directory {}: {error}",
                    directory.display()
                ));
            }
        };
        let mut slots = Vec::new();
        let mut skipped = Vec::new();
        let mut max_sequence: Option<u32> = None;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read save directory entry: {error}"))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("read file type for {}: {error}", path.display()))?;
            // Symlinks and directories are never followed by a rebuild.
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            // This rejects the index, manifest, receipt and staging names, and
            // generated autosaves stay owned by the autosave manifest.
            if SlotName::validate(stem).is_err() || is_generated_autosave_filename(stem) {
                continue;
            }
            let filename = stem.to_owned();
            match SaveHeader::read_from_payload(&path)
                .and_then(|header| SaveGame::from_header(&filename, &header))
            {
                Ok(slot) => {
                    if let Some(sequence) = savegame_sequence(&filename) {
                        max_sequence = Some(max_sequence.map_or(sequence, |max| max.max(sequence)));
                    }
                    slots.push(slot);
                }
                Err(error) => skipped.push((name, format!("{error:#}"))),
            }
        }
        slots.sort_by(|left, right| {
            (left.timestamp.parse::<u64>().ok(), left.filename.as_str())
                .cmp(&(right.timestamp.parse::<u64>().ok(), right.filename.as_str()))
        });
        let next_id = match max_sequence {
            Some(sequence) => sequence
                .checked_add(1)
                .ok_or_else(|| "save slot identifier space exhausted".to_owned())?,
            None => 0,
        };
        Ok(SaveScan {
            slots,
            skipped,
            next_id,
        })
    }

    /// Scan, then quarantine the unusable cache and return the rebuilt store.
    /// Nothing is published here; the caller finishes recovery first.
    fn rebuild_index(
        save_directory: &str,
        path: &Path,
        bytes: &CacheBytes,
        problem: &str,
        allow_partial: bool,
    ) -> Result<Self, String> {
        let scan = Self::scan_manual_slots(save_directory)?;
        let manager = scan.into_manager(save_directory, allow_partial)?;
        let quarantine = quarantine_invalid_cache(path, bytes)?;
        tracing::warn!(
            %problem,
            path = %quarantine.display(),
            "rebuilt unusable save index"
        );
        Ok(manager)
    }

    /// Load the save manager index from disk.
    ///
    /// A missing index starts empty (orphan payloads are deliberately not
    /// adopted). An unusable or invalid index is a cache failure: it is
    /// quarantined and rebuilt from the payload headers instead of blocking the
    /// store.
    pub fn load_index(save_directory: &str) -> Result<Self, String> {
        let path = Path::new(save_directory).join("saves.json");
        let mut rebuilt = false;
        let mut manager = match Self::read_index(&path)? {
            CacheRead::Missing => Self::new(save_directory.to_owned()),
            CacheRead::Loaded(IndexRead { index, bytes }) => {
                match Self::adopt_index(save_directory, index) {
                    Ok(manager) => manager,
                    Err(problem) => {
                        rebuilt = true;
                        Self::rebuild_index(
                            save_directory,
                            &path,
                            &CacheBytes::Retained(bytes),
                            &problem,
                            false,
                        )?
                    }
                }
            }
            CacheRead::Invalid { bytes, problem } => {
                rebuilt = true;
                Self::rebuild_index(save_directory, &path, &bytes, &problem, false)?
            }
        };
        // Validate the entire untrusted index before any recovery performs I/O.
        manager
            .reconcile_quick_slots()
            .map_err(|error| format!("recover quick saves: {error:#}"))?;
        manager
            .reconcile_owned_save()
            .map_err(|error| format!("recover owned save: {error:#}"))?;
        manager
            .reconcile_delete()
            .map_err(|error| format!("recover deletion: {error:#}"))?;
        for save in manager.catalog.iter() {
            save.validate_identity()
                .map_err(|error| format!("validate: {error:#}"))?;
        }
        if rebuilt {
            // Recovery may already have published; this guarantees the rebuilt
            // cache is durable even when no receipt existed.
            manager.publish_index()?;
        }
        Ok(manager)
    }

    /// Open the store without any durable mutation, for the recovery dialog.
    ///
    /// An unusable index is scanned with partial admission (a missing index
    /// keeps the store's deliberate orphan policy); an unusable autosave
    /// manifest is rebuilt in memory only. Receipts are applied leniently in
    /// memory: undecodable intent is logged and its payloads stay.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn open_read_only(save_directory: &str, reason: &str) -> Result<Self, String> {
        let path = Path::new(save_directory).join("saves.json");
        let mut manager = match Self::read_index(&path) {
            Ok(CacheRead::Missing) => Self::new(save_directory.to_owned()),
            Ok(CacheRead::Loaded(IndexRead { index, .. })) => {
                match Self::adopt_index(save_directory, index) {
                    Ok(manager) => manager,
                    Err(problem) => {
                        tracing::warn!(
                            %problem,
                            "save index cannot be adopted; scanning in read-only mode"
                        );
                        Self::scan_manual_slots(save_directory)?
                            .into_manager(save_directory, true)?
                    }
                }
            }
            Ok(CacheRead::Invalid { problem, .. }) => {
                tracing::warn!(
                    %problem,
                    "save index is unusable; scanning in read-only mode"
                );
                Self::scan_manual_slots(save_directory)?.into_manager(save_directory, true)?
            }
            Err(error) => {
                tracing::warn!(%error, "save index is unreadable; scanning in read-only mode");
                Self::scan_manual_slots(save_directory)?.into_manager(save_directory, true)?
            }
        };
        manager.read_only_reason = Some(reason.to_owned());
        manager.reconcile_read_only();
        manager
            .load_autosaves()
            .map_err(|error| format!("load autosave manifest: {error:#}"))?;
        Ok(manager)
    }

    /// Receipt interpretation without catalog publication, receipt retirement
    /// or payload deletion. A bad receipt must not hide intact saves.
    #[cfg(not(target_arch = "wasm32"))]
    fn reconcile_read_only(&mut self) {
        match recovery::quick_candidates(&self.save_directory, &self.quick_recovery_path()) {
            Ok(Some(slots)) => {
                for slot in slots {
                    if let Err(error) = self.catalog.upsert(slot, SlotState::Published) {
                        tracing::warn!("read-only quick-save recovery skipped a slot: {error:#}");
                    }
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("read-only quick-save recovery skipped: {error:#}"),
        }
        match recovery::owned_candidate(&self.save_directory, &self.owned_recovery_path()) {
            Ok(Some(slot)) => {
                if let Err(error) = self.catalog.upsert(slot, SlotState::Published) {
                    tracing::warn!("read-only owned-save recovery skipped a slot: {error:#}");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("read-only owned-save recovery skipped: {error:#}"),
        }
        match crate::persistence_input::read_bounded(
            &self.delete_recovery_path(),
            crate::persistence_input::SAVE_INDEX_BYTES,
            "save deletion recovery receipt",
        ) {
            Ok(bytes) => match serde_json::from_slice::<DeleteRecovery>(&bytes) {
                Ok(receipt) => {
                    if let Err(error) = self.catalog.remove_named(receipt.filename.as_str()) {
                        tracing::warn!("read-only deletion recovery skipped: {error:#}");
                    }
                }
                Err(error) => tracing::warn!(
                    "read-only deletion recovery is undecodable; payloads retained: {error}"
                ),
            },
            Err(crate::persistence_input::PersistenceInputError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!("read-only deletion recovery is unreadable: {error}"),
        }
    }

    pub(super) fn quick_recovery_path(&self) -> PathBuf {
        Path::new(&self.save_directory).join("quick-save-recovery.json")
    }

    /// Publish only receipt entries whose payload actually reached disk.
    /// A crash between rotation and new-save publication keeps the old quick
    /// entry and recovers the previous slot independently.
    pub(super) fn reconcile_quick_slots(&mut self) -> Result<()> {
        let Some(slots) =
            recovery::quick_candidates(&self.save_directory, &self.quick_recovery_path())?
        else {
            return Ok(());
        };
        for slot in slots {
            self.catalog.upsert(slot, SlotState::Published)?;
        }
        self.publish_index().map_err(anyhow::Error::msg)
    }

    pub(super) fn next_filename(&mut self) -> Result<String> {
        loop {
            let name = format!("Savegame_{:03}", self.next_id);
            self.next_id = self
                .next_id
                .checked_add(1)
                .context("save slot identifier space exhausted")?;
            #[cfg(not(target_arch = "wasm32"))]
            let root = Path::new(&self.save_directory);
            // symlink_metadata counts broken symlinks as occupied too; access
            // failures are not evidence that it is safe to replace a target.
            #[cfg(target_arch = "wasm32")]
            let occupied = false; // Browser manual slots are memory-only until an explicit unsupported write.
            #[cfg(not(target_arch = "wasm32"))]
            let occupied = {
                let mut occupied = false;
                for filename in [format!("{name}.json"), format!("{name}_thumb.png")] {
                    match std::fs::symlink_metadata(root.join(filename)) {
                        Ok(_) => occupied = true,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).context("cannot safely allocate save slot");
                        }
                    }
                }
                occupied
            };
            if !occupied && self.find_by_filename(&name).is_none() {
                return Ok(name);
            }
        }
    }

    /// Merge the independently committed autosave manifest into this manager.
    pub(crate) fn load_autosaves(&mut self) -> Result<()> {
        self.require_storage()?;
        use autosave_store::*;
        // The manifest owns menu metadata. Decode and validate only the selected
        // payload on load, so opening the menu never reads every saved simulation.
        let legacy_seed = AutosaveManifest {
            version: AUTOSAVE_MANIFEST_VERSION,
            saves: self
                .saves()
                .filter(|save| save.is_autosave())
                .cloned()
                .collect(),
        };
        let read_only = self.is_read_only();
        let mut rebuilt = false;
        let manifest = match load_manifest(self.save_directory())? {
            CacheRead::Loaded(manifest) => manifest,
            CacheRead::Missing => {
                // A crash between payload commit and manifest publication, or
                // an external deletion, must not let orphan collection delete a
                // complete self-describing recovery point.
                let scan = rebuild_manifest(self.save_directory())?;
                if scan.manifest.saves.is_empty() && scan.skipped.is_empty() {
                    legacy_seed
                } else {
                    rebuilt = true;
                    self.adopt_rebuilt_manifest(scan, None, "autosave manifest is missing")?
                }
            }
            CacheRead::Invalid { bytes, problem } => {
                rebuilt = true;
                let scan = rebuild_manifest(self.save_directory())?;
                self.adopt_rebuilt_manifest(scan, Some(&bytes), &problem)?
            }
        };
        manifest.validate_identity()?;
        // A rebuilt manifest may be missing a payload the scan could not
        // decode; collecting orphans would then delete a real recovery point.
        if !rebuilt && !read_only {
            garbage_collect_orphans(self.save_directory(), &manifest)?;
        }
        self.replace_autosaves(manifest.saves)?;
        Ok(())
    }

    /// Use a manifest rebuilt from payload files. A durable replacement is
    /// allowed only when every candidate decoded; read-only may use the
    /// decodable subset and never writes, quarantines or collects.
    fn adopt_rebuilt_manifest(
        &mut self,
        scan: autosave_store::AutosaveScan,
        bytes: Option<&CacheBytes>,
        problem: &str,
    ) -> Result<autosave_store::AutosaveManifest> {
        use autosave_store::*;
        let read_only = self.is_read_only();
        if !read_only && !scan.skipped.is_empty() {
            let problems = scan
                .skipped
                .iter()
                .map(|(name, error)| format!("{name}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(anyhow::anyhow!(
                "cannot rebuild autosave manifest; undecodable autosave payloads: {problems}"
            ));
        }
        for (name, error) in &scan.skipped {
            tracing::warn!(
                filename = %name,
                "skipping undecodable autosave payload during rebuild: {error}"
            );
        }
        if read_only {
            tracing::warn!(%problem, "using rebuilt autosave manifest read-only");
        } else {
            if let Some(bytes) = bytes {
                match quarantine_manifest(self.save_directory(), bytes) {
                    Ok(location) => tracing::warn!(
                        %problem,
                        quarantine = %location,
                        "rebuilt unusable autosave manifest"
                    ),
                    Err(error) => {
                        #[cfg(target_arch = "wasm32")]
                        tracing::warn!(
                            %problem,
                            "could not quarantine browser autosave manifest: {error:#}; replacing it"
                        );
                        #[cfg(not(target_arch = "wasm32"))]
                        return Err(error);
                    }
                }
            }
            persist_manifest(self.save_directory(), &scan.manifest)?;
        }
        Ok(scan.manifest)
    }
}
