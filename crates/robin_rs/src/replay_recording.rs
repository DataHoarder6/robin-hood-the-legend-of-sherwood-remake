//! Shared recording boundary used by simulation and synchronous save capture.
//! Save workers receive already linked payloads and never mutate this owner.

use crate::replay_archive::{MissionArchive, SaveReplayLink};
use crate::save_file::{GameSaveFile, ReplaySaveIdentity};
use anyhow::{Context, Result, ensure};
use robin_engine::replay::{ReplayHeader, ReplayRecorder, ReplaySaveMarker};
use robin_util::sync::lock;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::{Arc, Mutex};

pub(crate) struct Recording {
    recorder: ReplayRecorder,
    archive: Option<MissionArchive>,
    timeline: u32,
    sealed: bool,
    captured: std::collections::BTreeMap<ReplaySaveIdentity, (u32, u32)>,
}

#[derive(Clone)]
pub(crate) struct SharedReplayRecorder(Arc<Mutex<Recording>>);

/// Adopted archive boundary and the optional saved state it will restore.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReplayRestoreBoundary {
    pub(crate) ordinal: u32,
    pub(crate) timeline_frame: u32,
    /// None for an external save whose payload must be embedded instead.
    pub(crate) marker_ordinal: Option<u32>,
}

impl Serialize for SharedReplayRecorder {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("live mission recording")
    }
}
impl<'de> Deserialize<'de> for SharedReplayRecorder {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "recording requires live process ownership",
        ))
    }
}

impl From<ReplayRecorder> for SharedReplayRecorder {
    fn from(recorder: ReplayRecorder) -> Self {
        Self(Arc::new(Mutex::new(Recording {
            recorder,
            archive: None,
            timeline: 0,
            sealed: false,
            captured: Default::default(),
        })))
    }
}

impl SharedReplayRecorder {
    /// A weak, non-owning hook for voluntary reports. It publishes every
    /// complete JSONL record before a report copies the stream and stops
    /// working as soon as the attempt's recorder is retired.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn weak_flusher(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let weak = Arc::downgrade(&self.0);
        Arc::new(move || {
            weak.upgrade()
                .is_some_and(|recording| lock(&recording).recorder.flush().is_ok())
        })
    }

    pub(crate) fn archived(recorder: ReplayRecorder, archive: MissionArchive) -> Self {
        Self(Arc::new(Mutex::new(Recording {
            recorder,
            archive: Some(archive),
            timeline: 0,
            sealed: false,
            captured: Default::default(),
        })))
    }

    pub(crate) fn next_ordinal(&self) -> u32 {
        lock(&self.0).recorder.next_ordinal()
    }
    pub(crate) fn has_archive(&self) -> bool {
        lock(&self.0).archive.is_some()
    }
    pub(crate) fn captured_frame(&self, identity: ReplaySaveIdentity) -> Option<(u32, u32)> {
        lock(&self.0).captured.get(&identity).copied()
    }
    pub(crate) fn seal(self) -> ReplayHeader {
        let mut recording = lock(&self.0);
        // Save capture retains a shared owner after the gameplay lifecycle ends.
        // Seal that owner too, while retaining its archive for a later restore.
        recording.sealed = true;
        recording.recorder.recording_header().clone()
    }

    /// A save is an actual host event: record its boundary without advancing
    /// the engine or consuming commands still queued for the next transaction.
    pub(crate) fn persist_save_boundary(
        &self,
        save: &GameSaveFile,
    ) -> Result<Option<SaveReplayLink>> {
        let mut recording = lock(&self.0);
        if recording.sealed || recording.archive.is_none() {
            return Ok(None);
        }
        ensure!(
            save.header.mission_assets == recording.recorder.recording_header().mission_assets,
            "save assets differ from active recording"
        );
        let identity = save.replay_identity()?;
        let ReplaySaveIdentity::Payload(digest) = identity else {
            unreachable!("serialized save has a payload identity")
        };
        let ordinal = recording.recorder.next_ordinal();
        let timeline = recording.timeline;
        let hash = robin_engine::replay::state_hash(&save.engine);
        let marker = ReplaySaveMarker {
            state_hash: hash,
            timeline_frame: timeline,
        };
        let link = recording
            .archive
            .as_ref()
            .expect("checked archive")
            .marker_link(ordinal, marker, digest);
        recording.recorder.write_save_marker(ordinal, marker);
        assert!(
            recording.recorder.write_frame(
                ordinal,
                timeline,
                timeline,
                robin_engine::engine::SimulationFrameInput::default()
                    .with_hourglass(false)
                    .with_simulation_body_allowed(false),
                Vec::new(),
                ordinal.is_multiple_of(25).then_some(hash)
            )
        );
        recording
            .recorder
            .flush()
            .context("persist replay marker before saving")?;
        recording
            .archive
            .as_ref()
            .expect("checked archive")
            .sync_current()?;
        recording.captured.insert(identity, (ordinal, timeline));
        Ok(Some(link))
    }

    /// Preserve the entire prior history, then start a new physical file at
    /// this restore boundary. Returns the adopted recording ordinal, timeline
    /// frame, and optional save-marker target for the load event.
    pub(crate) fn restore(
        &self,
        save: &GameSaveFile,
        control: &crate::replay_service::ReplayRecordingControl,
    ) -> Result<ReplayRestoreBoundary> {
        // Include signed participant events from abandoned gameplay before
        // adopting the original archive's authority.
        let mut recording = lock(&self.0);
        recording.recorder.flush()?;
        // The payload schema is validated even when the replay link below is
        // rejected and the restore falls back to an embedded snapshot: an
        // invalid save must never become playable history by fallback.
        save.validate_current_schema()?;
        let mut link = save.header.replay.as_ref();
        let current = recording
            .archive
            .as_ref()
            .context("recording has no mission archive")?;
        current.sync_current()?;
        let other = link
            .filter(|link| std::path::Path::new(&link.mission_directory) != current.directory());
        // Validate the source before switching archives. An unavailable or
        // incompatible history must leave the original archive untouched and
        // keep a playable, explicitly unranked local continuation.
        let source = (|| -> Result<_> {
            let opened = other
                .map(|link| MissionArchive::open(std::path::Path::new(&link.mission_directory)))
                .transpose()?;
            let archive = opened.as_ref().unwrap_or(current);
            let (prefix, data, root) = archive.assembled_replay()?;
            ensure!(
                data.header().mission_assets == save.header.mission_assets,
                "loaded replay requires different mission assets"
            );
            Ok((opened, prefix, data, root))
        })();
        let (mut opened, mut prefix, mut data, mut root) = match source {
            Ok((opened, prefix, data, root)) => (opened, prefix, data, root),
            Err(error) if link.is_some() => {
                tracing::warn!(%error, "loaded save replay history cannot be continued; preserving source and recording an unranked embedded restore");
                let (prefix, data, root) = current.assembled_replay()?;
                link = None;
                (None, prefix, data, root)
            }
            Err(error) => return Err(error),
        };
        let (timeline, target) = if let Some(candidate) = link {
            let ReplaySaveIdentity::Payload(digest) = save.replay_identity()? else {
                unreachable!()
            };
            match opened
                .as_ref()
                .unwrap_or(current)
                .validate_link(candidate, &data, digest)
            {
                Ok(()) => (candidate.timeline_frame, Some(candidate.marker)),
                Err(error) => {
                    // A rejected link (stale digest, missing marker, …) is
                    // treated exactly like an unavailable source archive:
                    // preserve the current archive, discard the link, and
                    // continue with an embedded restore the caller records
                    // as tainted, instead of losing the whole recording.
                    tracing::warn!(%error, "loaded save replay reference cannot be validated; preserving source and recording an unranked embedded restore");
                    if opened.is_some() {
                        opened = None;
                        let (current_prefix, current_data, current_root) =
                            current.assembled_replay()?;
                        ensure!(
                            current_data.header().mission_assets == save.header.mission_assets,
                            "loaded replay requires different mission assets"
                        );
                        prefix = current_prefix;
                        data = current_data;
                        root = current_root;
                    }
                    link = None;
                    (recording.timeline, None)
                }
            }
        } else {
            tracing::warn!(
                "loaded save has no usable replay history reference; recording an embedded restore"
            );
            (recording.timeline, None)
        };
        let ordinal = data.frame_count();
        if let Some(opened) = opened {
            recording.archive = Some(opened);
        }
        let archive = recording.archive.as_mut().expect("checked archive");
        // A repeated restore at the same ordinal with the same link (e.g. a
        // second corrupt-link load before the first boundary committed)
        // reuses the already-staged reservation instead of failing; a
        // different ordinal/link still requires publication first.
        let already_staged = archive.has_staged_continuation(ordinal, link);
        if !already_staged {
            archive.stage_continuation(ordinal, link.cloned())?;
        }
        let primary = archive.writer()?;
        let mut mirror = control.begin_recording();
        // The mirror is best-effort: a prefix that no longer fits the spool
        // marks it unavailable (reported by later snapshots) but must not
        // fail the restore of the authoritative primary archive.
        if let Err(error) = mirror.write_all(&prefix).and_then(|()| mirror.flush()) {
            tracing::warn!(%error, "replay mirror spool unavailable during restore; continuing with the primary archive only");
        }
        let writer = crate::game_session::replay_init::continuation_writer(primary, mirror);
        recording.recorder = ReplayRecorder::continue_recording(writer, root, ordinal)?;
        recording.sealed = false;
        recording.timeline = timeline;
        recording.captured.clear();
        Ok(ReplayRestoreBoundary {
            ordinal,
            timeline_frame: timeline,
            marker_ordinal: target,
        })
    }

    pub(crate) fn write_save_marker(&self, ordinal: u32, marker: ReplaySaveMarker) {
        lock(&self.0).recorder.write_save_marker(ordinal, marker);
    }

    /// Persist the restore even when the caller exits or remains paused before
    /// admitting another gameplay frame. No chunk can be left with an orphan lb.
    pub(crate) fn commit_restore_boundary(
        &self,
        timeline: u32,
        hash: u64,
        _recording_index: &crate::mission_replays::RecordingIndex,
    ) -> Result<u32> {
        let mut recording = lock(&self.0);
        let ordinal = recording.recorder.next_ordinal();
        ensure!(
            recording.recorder.write_frame(
                ordinal,
                timeline,
                timeline,
                robin_engine::engine::SimulationFrameInput::default()
                    .with_hourglass(false)
                    .with_simulation_body_allowed(false),
                Vec::new(),
                ordinal.is_multiple_of(25).then_some(hash),
            ),
            "restore boundary is missing its load event"
        );
        recording.recorder.flush()?;
        recording
            .archive
            .as_mut()
            .context("restore boundary requires a mission archive")?
            .publish_continuation()?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let archive = recording.archive.as_ref().expect("committed archive");
            _recording_index.recording_started(&archive.directory().join(archive.current_chunk()));
        }
        Ok(recording.recorder.next_ordinal())
    }
    pub(crate) fn write_load_back(&self, ordinal: u32, target: u32, is_continue: bool) {
        lock(&self.0)
            .recorder
            .write_load_back(ordinal, target, is_continue);
    }
    pub(crate) fn write_load_snapshot(
        &self,
        ordinal: u32,
        bytes: Vec<u8>,
        timeline: u32,
        is_continue: bool,
    ) {
        lock(&self.0)
            .recorder
            .write_load_snapshot(ordinal, bytes, timeline, is_continue);
    }
    pub(crate) fn write_network_snapshot(
        &self,
        engine: &robin_engine::engine::Engine,
        timeline: u32,
    ) -> u32 {
        let mut recording = lock(&self.0);
        assert!(
            !recording.sealed,
            "network correction requires an active recording"
        );
        recording.recorder.write_network_snapshot(
            engine.encode_native_snapshot(),
            timeline,
            robin_engine::replay::state_hash(engine),
        );
        recording.timeline = timeline;
        recording.recorder.next_ordinal()
    }

    pub(crate) fn record_input_taint(
        &self,
        kind: robin_engine::replay_rankability::InputTaintKind,
        ordinal: u32,
    ) {
        lock(&self.0).recorder.record_input_taint(kind, ordinal);
    }
    pub(crate) fn write_frame(
        &self,
        ordinal: u32,
        before: u32,
        after: u32,
        input: robin_engine::engine::SimulationFrameInput,
        controls: Vec<robin_engine::replay::ReplayHostControl>,
        hash: Option<u64>,
    ) -> bool {
        let mut recording = lock(&self.0);
        if recording.sealed {
            return false;
        }
        let written = recording
            .recorder
            .write_frame(ordinal, before, after, input, controls, hash);
        if written {
            recording.timeline = after;
        }
        written
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::game::Game;
    use crate::host::Host;
    use crate::replay_archive::MissionArchive;
    use crate::replay_service::ReplayService;
    use crate::save_file::SaveProvenance;
    use robin_engine::engine::{Engine, SimulationFrameInput};
    use robin_engine::mission_assets::MissionAssetDescriptor;
    use robin_engine::replay_rankability::{InputTaintKind, RankedIneligibilityReason};
    use std::sync::Arc;

    fn test_descriptor() -> MissionAssetDescriptor {
        MissionAssetDescriptor::built_in("Mission_17", "Map_17", "Map_17").unwrap()
    }

    fn hourglass_input() -> SimulationFrameInput {
        SimulationFrameInput {
            run_hourglass: true,
            ..Default::default()
        }
    }

    /// Archive-backed recording (primary archive chunk + spool mirror) with
    /// one persisted save boundary. With `big_network_snapshot`, frame 0 is
    /// a network correction whose JSON line alone exceeds 16 MiB, so the
    /// assembled continuation prefix also exceeds it.
    fn restore_fixture(
        big_network_snapshot: bool,
    ) -> (
        tempfile::TempDir,
        Arc<ReplayService>,
        SharedReplayRecorder,
        GameSaveFile,
        Engine,
    ) {
        let root = tempfile::tempdir().unwrap();
        let descriptor = test_descriptor();
        let mut assets = robin_engine::engine::LevelAssets::new();
        let engine = Engine::new_for_test(
            800.0,
            600.0,
            robin_engine::campaign::Campaign::default(),
            &mut assets,
        )
        .unwrap();
        let host = Host::scratch(800.0, 600.0);
        let mut game = Game::default();
        game.set_mission_assets(descriptor.clone()).unwrap();

        let service = Arc::new(ReplayService::default());
        let archive = MissionArchive::create(&root.path().join("mission")).unwrap();
        let writer = crate::game_session::replay_init::root_writer(
            archive.writer().unwrap(),
            service.recording().begin_recording(),
        );
        let mut recorder = ReplayRecorder::with_writer(
            writer,
            "Mission_17".into(),
            descriptor.clone(),
            0,
            Default::default(),
            engine.campaign(),
        )
        .unwrap();
        if big_network_snapshot {
            recorder.write_network_snapshot(vec![255u8; 5 * 1024 * 1024], 0, 4242);
        }
        let recorder = SharedReplayRecorder::archived(recorder, archive);
        assert!(recorder.write_frame(
            recorder.next_ordinal(),
            0,
            1,
            hourglass_input(),
            Vec::new(),
            None,
        ));
        service
            .recording()
            .install_capture_recorder(Some(recorder.clone()));
        let mut save = GameSaveFile::capture_with_game(
            &engine,
            &host,
            &game,
            17,
            descriptor,
            "checkpoint".into(),
            SaveProvenance::new("Mission 17".into(), 0, "Restore Test".into()).unwrap(),
        )
        .unwrap();
        service.recording().attach_save_boundary(&mut save).unwrap();
        assert!(save.header.replay.is_some(), "fixture save must be linked");
        (root, service, recorder, save, engine)
    }

    #[test]
    fn validate_link_failure_falls_back_to_embedded_tainted_restore() {
        let (root, service, recorder, mut save, engine) = restore_fixture(false);
        save.header.replay.as_mut().unwrap().payload_digest[0] ^= 1;
        let boundary = recorder
            .restore(&save, &service.recording())
            .expect("validate_link failure must fall back like an unavailable source");
        assert_eq!(
            boundary.marker_ordinal, None,
            "rejected link must restore embedded, not by marker"
        );
        // Mirror the production caller: embedded snapshot plus StateLoad taint.
        recorder.write_load_snapshot(
            boundary.ordinal,
            serde_json::to_vec(&save).unwrap(),
            boundary.timeline_frame,
            false,
        );
        recorder.record_input_taint(InputTaintKind::StateLoad, boundary.ordinal);
        recorder
            .commit_restore_boundary(
                boundary.timeline_frame,
                robin_engine::replay::state_hash(&engine),
                &crate::mission_replays::RecordingIndex::disabled(),
            )
            .unwrap();
        assert!(recorder.write_frame(
            recorder.next_ordinal(),
            boundary.timeline_frame,
            boundary.timeline_frame + 1,
            hourglass_input(),
            Vec::new(),
            None,
        ));
        let replay = crate::replay_archive::load_directory(&root.path().join("mission")).unwrap();
        assert!(
            replay
                .load_back_for_frame(boundary.ordinal)
                .is_some_and(|load| load.snapshot.is_some()),
            "fallback restore must embed the save payload"
        );
        assert_eq!(
            replay.ranked_submission_verdict(),
            Err(RankedIneligibilityReason::Input(InputTaintKind::StateLoad)),
            "submission must be unavailable for the taint, not lost with the spool"
        );
        let mirrored = service
            .exports()
            .snapshot()
            .expect("mirror spool must survive a rejected link")
            .parse_sync()
            .expect("mirror spool must stay parseable");
        assert_eq!(mirrored.frame_count(), replay.frame_count());
    }

    #[test]
    fn continuation_prefix_over_16mib_restores() {
        let (root, service, recorder, save, engine) = restore_fixture(true);
        let boundary = recorder
            .restore(&save, &service.recording())
            .expect("continuation prefix over 16 MiB must restore by marker");
        assert!(
            boundary.marker_ordinal.is_some(),
            "valid link must keep marker restore"
        );
        recorder.write_load_back(boundary.ordinal, boundary.marker_ordinal.unwrap(), false);
        recorder
            .commit_restore_boundary(
                boundary.timeline_frame,
                robin_engine::replay::state_hash(&engine),
                &crate::mission_replays::RecordingIndex::disabled(),
            )
            .unwrap();
        let replay = crate::replay_archive::load_directory(&root.path().join("mission")).unwrap();
        let network = replay
            .load_back_for_frame(0)
            .expect("prefix network snapshot")
            .snapshot
            .as_ref()
            .expect("network snapshot payload");
        assert_eq!(network.payload.len(), 5 * 1024 * 1024);
        let mirrored = service
            .exports()
            .snapshot()
            .expect("mirror must contain the big prefix")
            .parse_sync()
            .expect("mirror prefix must parse");
        assert_eq!(mirrored.frame_count(), replay.frame_count());
    }
}
