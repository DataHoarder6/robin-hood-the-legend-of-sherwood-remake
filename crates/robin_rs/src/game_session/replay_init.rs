//! Replay recorder/player and rollback-checker setup.
//!
//! Houses the `TeeWriter` adapter, the default replay path picker, the
//! `ReplayAndRollback` bundle, and `init_replay_and_rollback` itself.

use crate::rewind::RewindBuffer;
use crate::rollback_checker::RollbackChecker;
use robin_engine::engine::LevelAssets;
use robin_engine::replay::{ReplayPlayer, ReplayRecorder};
use robin_engine::replay_rankability::InputTaintKind;
use std::collections::BTreeSet;
use std::sync::Arc;

fn mission_start_input_taints(
    headless: bool,
    mission_start_reveal_all: bool,
    restarted: bool,
) -> BTreeSet<InputTaintKind> {
    let mut taints = BTreeSet::new();
    if headless {
        taints.insert(InputTaintKind::HeadlessAutomation);
    }
    if mission_start_reveal_all {
        taints.insert(InputTaintKind::DebugInputInjection);
    }
    if restarted {
        taints.insert(InputTaintKind::MissionRestart);
    }
    taints
}

/// `Write` adapter that forwards bytes to a primary sink (the
/// mission chunk on native or browser storage) and to the bounded segmented replay
/// spool used by the script-RPC `get-replay` endpoint.
///
/// The primary is authoritative: its failures poison the mirror and fail the
/// write. The mirror is best-effort: spool backpressure or failure is logged
/// once, marks the mirror unavailable for this mission, and never fails the
/// primary write, flush, or recorder construction — mirror loss is reported
/// through the spool snapshot becoming unavailable, not by losing the
/// durable archive or mission initialisation.
///
/// Only used by `init_replay_and_rollback`; kept here (rather than in
/// `replay`) so the recorder itself stays filesystem-agnostic.
struct TeeWriter {
    primary: Box<dyn std::io::Write + Send>,
    mirror: crate::replay_service::ReplaySpoolWriter,
    skip_mirror_header: bool,
    mirror_unavailable: bool,
}

impl TeeWriter {
    fn mark_mirror_unavailable(&mut self, context: &str, error: &std::io::Error) {
        if !self.mirror_unavailable {
            self.mirror_unavailable = true;
            tracing::warn!(
                "replay mirror spool unavailable ({context}): {error}; \
                 continuing with the primary archive only"
            );
        }
    }
}

impl std::io::Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Preflight known spool backpressure before changing the durable
        // file, but a mirror failure no longer rejects the primary write.
        let mirror_len = if self.skip_mirror_header {
            buf.iter()
                .position(|byte| *byte == b'\n')
                .map_or(0, |newline| buf.len() - newline - 1)
        } else {
            buf.len()
        };
        if !self.mirror_unavailable
            && let Err(error) = self.mirror.preflight_write(mirror_len)
        {
            self.mark_mirror_unavailable("preflight", &error);
        }
        let written = match self.primary.write(buf) {
            Ok(written) => written,
            Err(error) => {
                self.mirror
                    .poison(format!("primary replay write failed: {error}"));
                return Err(error);
            }
        };
        if written == 0 && !buf.is_empty() {
            let error = std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "primary replay writer made no progress",
            );
            self.mirror
                .poison(format!("primary replay write failed: {error}"));
            return Err(error);
        }
        let accepted = &buf[..written];
        let mirrored = if self.skip_mirror_header {
            match accepted.iter().position(|byte| *byte == b'\n') {
                Some(end) => {
                    self.skip_mirror_header = false;
                    &accepted[end + 1..]
                }
                None => &[],
            }
        } else {
            accepted
        };
        if !self.mirror_unavailable
            && !mirrored.is_empty()
            && let Err(error) = std::io::Write::write_all(&mut self.mirror, mirrored)
        {
            self.mark_mirror_unavailable("write", &error);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Err(error) = self.primary.flush() {
            self.mirror
                .poison(format!("primary replay flush failed: {error}"));
            return Err(error);
        }
        if !self.mirror_unavailable
            && let Err(error) = std::io::Write::flush(&mut self.mirror)
        {
            self.mark_mirror_unavailable("flush", &error);
        }
        Ok(())
    }
}

/// `None` when no install root exists; recording then needs an explicit
/// `--record` path rather than a replay written next to the process.
#[cfg(not(target_arch = "wasm32"))]
fn default_replay_path() -> Option<String> {
    let dir = crate::install_home::replay_directory()?;
    // `%:z` → `+HH:MM`; we strip the inner colon so the whole stamp is
    // filesystem-safe (e.g. `2026-04-17T09-32-15+02-00`).
    let stamp = jiff::Zoned::now()
        .strftime("%Y-%m-%dT%H-%M-%S%:z-%3f")
        .to_string()
        .replace(':', "-");
    Some(
        dir.join(format!("{stamp}.mission"))
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(all(not(target_arch = "wasm32"), not(test)))]
fn replay_debug_log_path(replay_path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(replay_path);
    let filename = path
        .file_name()
        .map(|name| format!("{}.debug.log", name.to_string_lossy()))
        .unwrap_or_else(|| "replay.debug.log".to_string());
    path.with_file_name(filename)
}

/// Start a separate artifact after restoring the exact bootstrap checkpoint.
/// Never overwrite the terminal attempt, including an explicit --record path.
pub(super) fn restart_recording(
    control: &crate::replay_service::ReplayRecordingControl,
    _recording_index: &crate::mission_replays::RecordingIndex,
    header: robin_engine::replay::ReplayHeader,
) -> std::io::Result<ReplayRecorder> {
    let mirror = control.begin_recording();
    #[cfg(all(not(target_arch = "wasm32"), not(test)))]
    let primary: Box<dyn std::io::Write + Send> = {
        let default_path = default_replay_path()
            .ok_or_else(|| std::io::Error::other("no install directory for replays"))?;
        let default_path = std::path::PathBuf::from(default_path);
        let directory = default_path
            .parent()
            .expect("default replay path has a directory");
        std::fs::create_dir_all(directory)?;
        let (file, path) = tempfile::Builder::new()
            .prefix("restart-")
            .suffix(crate::main_entry::RHREC_EXT)
            .tempfile_in(directory)?
            .keep()
            .map_err(|error| error.error)?;
        tracing::info!("Recording restarted replay → {}", path.display());
        _recording_index.recording_started(&path);
        crate::bug_report::set_replay(&path);
        let log_path = replay_debug_log_path(path.to_str().expect("replay directory is UTF-8"));
        if let Err(error) = crate::set_replay_log_file(&log_path) {
            tracing::warn!("Failed to create restarted replay debug log: {error}");
        }
        Box::new(file)
    };
    #[cfg(any(target_arch = "wasm32", test))]
    let primary: Box<dyn std::io::Write + Send> = Box::new(std::io::sink());
    ReplayRecorder::from_recording_header(
        Box::new(TeeWriter {
            primary,
            mirror,
            skip_mirror_header: false,
            mirror_unavailable: false,
        }),
        header,
    )
}

pub(super) fn init_recording(
    replay_campaign: &robin_engine::campaign::Campaign,
    assets: &LevelAssets,
    args: &crate::main_entry::MissionRequest,
    mission_id: &str,
    mission_assets: robin_engine::mission_assets::MissionAssetDescriptor,
    engine_rng_seed: u64,
    engine_sim_config: robin_engine::engine::SimConfig,
    is_multiplayer: bool,
    local_is_host: bool,
) -> Result<Option<crate::replay_recording::SharedReplayRecorder>, super::MissionError> {
    use super::MissionError;
    // No recording while playing back (either source).
    let is_playing_back = args.replay_data.is_some() || args.replay.is_some();
    // D-c: a browser multiplayer client (local seat not HOST) gets no recorder
    // at all — no competing canonical replay and no per-frame browser-storage
    // writes. The native host's server-ordered replay is the canonical record;
    // native clients keep their diagnostic recordings. `cfg!` keeps the wasm
    // decision in this one place while the pure predicate stays unit-testable
    // from native builds.
    let is_wasm = cfg!(target_arch = "wasm32");
    let browser_mp_client = is_wasm && is_multiplayer && !local_is_host;
    let wants_recording =
        should_record_local_replay(is_playing_back, args.config.capture.map_output.is_some())
            && browser_recording_allowed(is_wasm, is_multiplayer, local_is_host);
    if browser_mp_client && !is_playing_back {
        tracing::info!(
            "multiplayer: browser client does not record; the host's canonical replay is the shared record"
        );
    }
    // No recording path is resolved for playback or a gated browser client;
    // every other case keeps its previous path resolution (including errors).
    #[cfg(not(target_arch = "wasm32"))]
    let replay_path = if is_playing_back || browser_mp_client {
        None
    } else {
        match args.config.cli.record.clone() {
            Some(path) => Some(path),
            None => Some(default_replay_path().ok_or_else(|| {
                MissionError::replay(
                    "no install directory for replays; pass --record <path>".to_owned(),
                )
            })?),
        }
    };
    #[cfg(target_arch = "wasm32")]
    let replay_path = if is_playing_back || browser_mp_client {
        None
    } else {
        match crate::replay_archive::browser_recording_directory() {
            Ok(path) => Some(path),
            Err(error) => {
                return Err(MissionError::replay(format!(
                    "Browser replay storage is unavailable: {error:#}"
                )));
            }
        }
    };
    // A fresh mission gets a fresh generation of the bounded spool. The
    // returned sole writer publishes only complete recorder flush boundaries.
    let rpc_spool = args
        .config
        .global_options
        .replay_recording()
        .begin_recording();
    // One-shot mission-map rendering exits before the first simulation
    // frame, so producing an empty replay (and its debug log) would only be
    // an unrelated filesystem side effect of the capture tool.
    let mut recorder = if !wants_recording {
        None
    } else {
        let path = replay_path.as_deref().expect("live recording path");
        let archive = crate::replay_archive::MissionArchive::create(std::path::Path::new(path));
        let (primary, archive) = archive
            .and_then(|archive| Ok((archive.writer()?, archive)))
            .map_err(|error| {
                MissionError::replay(format!("Failed to create mission recording: {error:#}"))
            })?;

        // `mission_id` (e.g. `"Dem_Lei_MP"`, `"Sherwood"`) is the
        // `.rhm` filename — stamped into the header so a later
        // `--replay` picks the right mission without threading the
        // campaign index through. `replay_campaign` is the exact clone made
        // immediately before Engine construction; the engine-owned campaign
        // may already have been changed by level initialization (Sherwood
        // clears its mission team after using it to spawn PCs).
        {
            let writer: Box<dyn std::io::Write + Send> = Box::new(TeeWriter {
                primary,
                mirror: rpc_spool,
                skip_mirror_header: false,
                mirror_unavailable: false,
            });
            let spellforge_package = assets
                .attachments
                .spellforge_runtime
                .as_ref()
                .map(|runtime| runtime.package().clone());
            match ReplayRecorder::with_writer_and_mission_catalog(
                writer,
                mission_id.to_string(),
                mission_assets.clone(),
                engine_rng_seed,
                engine_sim_config,
                replay_campaign,
                spellforge_package,
                Some(assets.profile_manager.missions.clone()),
            ) {
                Ok(rec) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        crate::bug_report::set_replay(archive.directory());
                        args.config
                            .global_options
                            .recording_index()
                            .recording_started(&archive.directory().join(archive.current_chunk()));
                        if let Err(error) =
                            crate::set_replay_log_file(archive.directory().join("replay.debug.log"))
                        {
                            tracing::warn!("Failed to create replay log: {error}");
                        }
                    }
                    tracing::info!(
                        "Recording mission replay → {}",
                        archive.directory().display()
                    );
                    Some(crate::replay_recording::SharedReplayRecorder::archived(
                        rec, archive,
                    ))
                }
                Err(error) => {
                    return Err(MissionError::replay(format!(
                        "Failed to initialize replay recorder: {error}"
                    )));
                }
            }
        }
    };

    if let Some(recorder) = recorder.as_mut() {
        for kind in mission_start_input_taints(
            args.config.cli.headless,
            args.config.capture.reveal_all,
            args.mission_restart,
        ) {
            recorder.record_input_taint(kind, 0);
        }
    }
    args.config
        .global_options
        .replay_recording()
        .install_capture_recorder(recorder.clone());
    Ok(recorder)
}

#[cfg(test)]
pub(crate) fn root_writer(
    primary: Box<dyn std::io::Write + Send>,
    mirror: crate::replay_service::ReplaySpoolWriter,
) -> Box<dyn std::io::Write + Send> {
    Box::new(TeeWriter {
        primary,
        mirror,
        skip_mirror_header: false,
        mirror_unavailable: false,
    })
}

pub(crate) fn continuation_writer(
    primary: Box<dyn std::io::Write + Send>,
    mirror: crate::replay_service::ReplaySpoolWriter,
) -> Box<dyn std::io::Write + Send> {
    Box::new(TeeWriter {
        primary,
        mirror,
        skip_mirror_header: true,
        mirror_unavailable: false,
    })
}

/// Identity of the mission a replay records or must match on playback: the
/// fields a replay header pins before Engine construction.
pub(super) struct ReplayMissionIdentity<'a> {
    pub(super) mission_id: &'a str,
    pub(super) mission_assets: robin_engine::mission_assets::MissionAssetDescriptor,
    pub(super) rng_seed: u64,
    pub(super) sim_config: robin_engine::engine::SimConfig,
}

/// Bundle of determinism-related mission state built by
/// [`init_replay_and_rollback`] — replay recorder, replay player,
/// rollback checker, and the hold-to-rewind snapshot buffer.
pub(super) struct ReplayAndRollback {
    pub(super) recording_control: crate::replay_service::ReplayRecordingControl,
    pub(super) recorder: Option<crate::replay_recording::SharedReplayRecorder>,
    pub(super) player: Option<ReplayPlayer>,
    pub(super) rollback_checker: Option<RollbackChecker>,
    pub(super) rewind_buffer: RewindBuffer,
    /// Final value of the "start paused" toggle — true if either
    /// `--start-paused` was passed on the command line, or a pending
    /// `load-replay` RPC call requested it.
    pub(super) start_paused: bool,
}

fn should_record_local_replay(is_playing_back: bool, mission_start_map: bool) -> bool {
    !is_playing_back && !mission_start_map
}

/// Platform/multiplayer recording policy (D-c), as a pure predicate so the
/// wasm branch can be pinned from native tests: a browser build in a
/// multiplayer session whose local seat is not the host records nothing.
/// Browsers cannot host today, so the wasm+multiplayer+host cell is
/// record-allowed by policy but unreachable in production. Native builds are
/// unaffected in every cell (native clients keep diagnostic recordings), and
/// browser single-player is unaffected.
fn browser_recording_allowed(is_wasm: bool, is_multiplayer: bool, is_host: bool) -> bool {
    !(is_wasm && is_multiplayer && !is_host)
}

/// Wire up replay recording / playback, the runtime rollback checker,
/// and the hold-to-rewind snapshot buffer.
///
/// Record-by-default: when `--record` is omitted and we're not
/// replaying, drop a recording into `<data_dir>/robin_hood/replays/`
/// with an ISO-8601 timestamp name so every session can be re-run
/// deterministically later.  Pass `--record <path>` to override the
/// destination, or `--replay <path>` to disable recording entirely.
///
/// Replay seed/config/campaign metadata has already been applied before
/// Engine construction; this function only attaches playback/recording and
/// rollback instrumentation to that frame-0 state.
pub(super) fn init_replay_and_rollback(
    replay_campaign: &robin_engine::campaign::Campaign,
    assets: Arc<LevelAssets>,
    args: &crate::main_entry::MissionRequest,
    mission: ReplayMissionIdentity<'_>,
    is_multiplayer: bool,
    local_is_host: bool,
    prepared_recorder: Option<crate::replay_recording::SharedReplayRecorder>,
) -> Result<ReplayAndRollback, super::MissionError> {
    let ReplayMissionIdentity {
        mission_id,
        mission_assets,
        rng_seed: engine_rng_seed,
        sim_config: engine_sim_config,
    } = mission;
    // Every queued replay must be converted into `args.replay_data` before
    // mission construction. Reseeding an already-built Engine cannot recreate
    // random draws performed during level initialization.
    assert!(
        args.config
            .global_options
            .replay_launches()
            .pending_mission()
            .is_none(),
        "pending replay must be consumed and supplied before mission Engine construction"
    );
    assert!(
        args.replay.is_none(),
        "raw replay input must be decoded before mission Engine construction"
    );

    let is_playing_back = args.replay_data.is_some();
    let recorder = if prepared_recorder.is_some() {
        prepared_recorder
    } else {
        init_recording(
            replay_campaign,
            &assets,
            args,
            mission_id,
            mission_assets.clone(),
            engine_rng_seed,
            engine_sim_config,
            is_multiplayer,
            local_is_host,
        )?
    };
    let player = if let Some(data) = args.replay_data.clone() {
        assert_eq!(
            data.header().mission_assets,
            mission_assets,
            "replay mission asset descriptor does not match the assets mounted for playback"
        );
        let local_spellforge_package = assets
            .attachments
            .spellforge_runtime
            .as_ref()
            .map(|runtime| runtime.package());
        assert_eq!(
            data.header().spellforge_package.as_ref(),
            local_spellforge_package,
            "replay Spellforge package does not match the loaded mission package"
        );
        tracing::info!(
            "Loaded replay (decoded): mission `{}`, {} frames, seed {}",
            data.header().mission_id,
            data.frame_count(),
            data.header().rng_seed,
        );
        // No restore_rng_from_seed here: see EngineArgs setup in
        // `load_level_and_sprite_bank` — the engine RNG was already
        // seeded at construction with this header's seed.
        Some(ReplayPlayer::new(data))
    } else {
        None
    };

    assert_eq!(
        is_playing_back,
        player.is_some(),
        "requested replay must be attached before gameplay starts"
    );
    tracing::info!(
        playback = player.is_some(),
        recording = recorder.is_some(),
        "mission replay mode"
    );

    // Rollback checker rewinds 25 frames every sim frame and re-simulates
    // to verify determinism. Disabled during replay playback (no new
    // commands to verify), when `--rollback-check=false`, on wasm, and
    // in multiplayer. Multiplayer still logs real host/client desyncs
    // through authoritative state-hash comparison; the local rollback
    // checker is too expensive to run inside the live netcode loop.
    let rollback_checker = if args.config.cli.rollback_check
        && player.is_none()
        && !cfg!(target_arch = "wasm32")
        && !is_multiplayer
    {
        let rollback_replay_path = args.config.cli.record.clone();
        Some(RollbackChecker::new(assets, rollback_replay_path))
    } else {
        if is_multiplayer && args.config.cli.rollback_check && player.is_none() {
            tracing::info!(
                "multiplayer: rollback checker disabled; using host state-hash desync logs"
            );
        }
        None
    };

    // Hold-to-rewind buffer keeps exponentially-spaced pre-tick sim
    // clones so BACKSPACE can replay the game backwards at normal
    // speed.  Disabled during replay playback because the replay path
    // owns the command stream.
    let rewind_buffer = RewindBuffer::new();

    Ok(ReplayAndRollback {
        recording_control: args.config.global_options.replay_recording(),
        recorder,
        player,
        rollback_checker,
        rewind_buffer,
        start_paused: args.start_paused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn recording_archive_creation_failure_rejects_mission_initialization() {
        let directory = tempfile::tempdir().unwrap();
        let save_root = directory.path().to_string_lossy().into_owned();
        let mut players =
            robin_engine::player_profile::PlayerProfileManager::new(save_root.clone());
        let player = players.create_profile(
            "Recording Failure Test".into(),
            robin_engine::player_profile::DifficultyLevel::Medium,
        );
        players.set_active(player);
        let application_context = crate::host::ApplicationContext::complete(
            crate::player_profile_store::PlayerProfileStore::for_directory(&save_root),
            Default::default(),
            players,
            crate::key_config_store::KeyConfigStore::new(save_root),
            None,
        )
        .unwrap();
        let blocker = directory.path().join("not-a-directory");
        std::fs::write(&blocker, b"occupied").unwrap();
        let args = crate::main_entry::MissionRequest::from(crate::main_entry::LaunchConfig {
            global_options: application_context,
            cli: crate::main_entry::CliArgs {
                record: Some(blocker.join("recording").to_string_lossy().into_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let error = init_recording(
            &Default::default(),
            &LevelAssets::new(),
            &args,
            "Fixture",
            robin_engine::mission_assets::MissionAssetDescriptor::built_in(
                "Fixture", "Fixture", "Fixture",
            )
            .unwrap(),
            0,
            Default::default(),
            false,
            true,
        )
        .err()
        .expect("recording creation failure must reject setup");
        assert!(
            error
                .to_string()
                .contains("Failed to create mission recording")
        );
        assert_eq!(std::fs::read(blocker).unwrap(), b"occupied");
    }
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    #[should_panic(
        expected = "raw replay input must be decoded before mission Engine construction"
    )]
    fn replay_attachment_rejects_raw_input_before_recording_or_file_access() {
        let directory = tempfile::tempdir().unwrap();
        let save_root = directory.path().to_string_lossy().into_owned();
        let mut players =
            robin_engine::player_profile::PlayerProfileManager::new(save_root.clone());
        let player = players.create_profile(
            "Replay Attachment Test".into(),
            robin_engine::player_profile::DifficultyLevel::Medium,
        );
        players.set_active(player);
        let application_context = crate::host::ApplicationContext::complete(
            crate::player_profile_store::PlayerProfileStore::for_directory(&save_root),
            Default::default(),
            players,
            crate::key_config_store::KeyConfigStore::new(save_root),
            None,
        )
        .unwrap();
        let args = crate::main_entry::MissionRequest::from(crate::main_entry::LaunchConfig {
            global_options: application_context,
            cli: crate::main_entry::CliArgs {
                replay: Some("must-not-be-read.rhrec.jsonl".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        init_replay_and_rollback(
            &Default::default(),
            Arc::new(LevelAssets::new()),
            &args,
            ReplayMissionIdentity {
                mission_id: "Fixture",
                mission_assets: robin_engine::mission_assets::MissionAssetDescriptor::built_in(
                    "Fixture", "Fixture", "Fixture",
                )
                .unwrap(),
                rng_seed: 0,
                sim_config: Default::default(),
            },
            false,
            true,
            None,
        )
        .expect("raw replay rejection must precede fallible recording setup");
    }

    struct ControlledPrimary {
        bytes: Arc<Mutex<Vec<u8>>>,
        max_write: usize,
        fail_write: Arc<AtomicBool>,
        fail_flush: Arc<AtomicBool>,
    }

    impl std::io::Write for ControlledPrimary {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_write.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("injected primary write failure"));
            }
            let written = self.max_write.min(buf.len());
            self.bytes
                .lock()
                .expect("controlled replay primary poisoned")
                .extend_from_slice(&buf[..written]);
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush.swap(false, Ordering::SeqCst) {
                Err(std::io::Error::other("injected primary flush failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn tee_mirrors_exact_primary_short_write_prefixes() {
        let service = crate::replay_service::ReplayService::default();
        let primary_bytes = Arc::new(Mutex::new(Vec::new()));
        let mut tee = TeeWriter {
            primary: Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: 3,
                fail_write: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
            }),
            mirror: service.begin_recording(),
            skip_mirror_header: false,
            mirror_unavailable: false,
        };
        tee.write_all(b"complete replay record\n").unwrap();
        tee.flush().unwrap();
        assert_eq!(
            primary_bytes
                .lock()
                .expect("controlled replay primary poisoned")
                .as_slice(),
            b"complete replay record\n"
        );
        assert_eq!(
            service.snapshot_bytes().unwrap(),
            b"complete replay record\n"
        );
    }

    #[test]
    fn header_with_large_spellforge_package_exports() {
        use robin_engine::mission_assets::{
            ArchiveIdentity, ArchiveMissionAssets, InstalledArchiveLocator, InstalledModsRoot,
            MissionAssetDescriptor,
        };
        use robin_engine::spellforge::{SpellforgePackage, SpellforgeScriptMode};
        use std::collections::BTreeMap;

        let descriptor = MissionAssetDescriptor::archive(
            "BigMission",
            "Map_1",
            "Map_1",
            ArchiveMissionAssets {
                mission_archive: ArchiveIdentity {
                    sha256: [7; 32],
                    bytes: 999,
                },
                selected_rhm_entry: "BigMission.rhm".into(),
                shared_archive: None,
                installed: Some(InstalledArchiveLocator {
                    root: InstalledModsRoot::ConfiguredMods,
                    mission_relative_path: "mods/BigMission.rhm".into(),
                    shared_relative_path: None,
                }),
                distributed_cache: None,
            },
        )
        .unwrap();
        let source = vec![255u8; 8 * 1024 * 1024];
        let mut package = SpellforgePackage {
            contract_version: robin_engine::spellforge::SPELLFORGE_CONTRACT_VERSION,
            vm_abi: format!(
                "{}{}",
                robin_engine::spellforge::SPELLFORGE_VM_ABI_SCHEME,
                "5a".repeat(32)
            ),
            script_mode: SpellforgeScriptMode::Replace,
            entrypoint: "bigmission.lua".into(),
            files: BTreeMap::from([("bigmission.lua".to_owned(), source.clone())]),
            sha256: [0; 32],
        };
        package.sha256 = package.computed_sha256();
        package.validate_wire().unwrap();

        let service = Arc::new(crate::replay_service::ReplayService::default());
        let primary_bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = root_writer(
            Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: usize::MAX,
                fail_write: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
            }),
            service.begin_recording(),
        );
        let mut recorder = ReplayRecorder::with_writer_and_spellforge_package(
            writer,
            "BigMission".into(),
            descriptor,
            7,
            Default::default(),
            &Default::default(),
            Some(package),
        )
        .expect("large Spellforge header must not fail recorder construction through the mirror");
        assert!(recorder.write_frame(
            0,
            0,
            1,
            robin_engine::engine::SimulationFrameInput {
                run_hourglass: true,
                ..Default::default()
            },
            Vec::new(),
            None,
        ));
        recorder.flush().unwrap();
        let primary = primary_bytes.lock().unwrap().clone();
        assert!(
            primary.len() > 16 * 1024 * 1024,
            "header line should exceed the old 16 MiB cap, got {} bytes",
            primary.len()
        );

        let rx = service.exports().export();
        let compact = rx.recv_blocking().unwrap().unwrap();
        let (_, replay) = robin_replay_format::decode_compact(&compact).unwrap();
        assert_eq!(replay.header().mission_id, "BigMission");
        assert_eq!(
            replay.header().spellforge_package.as_ref().unwrap().files["bigmission.lua"],
            source
        );
    }

    #[test]
    fn mirror_failure_does_not_kill_primary() {
        // A spool at its total cap must become unavailable without failing
        // the primary archive or recorder construction (mission init maps a
        // recorder-construction error to a mission error).
        let spool = crate::replay_service::ReplaySpool::new(4096);
        let primary_bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = root_writer(
            Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: usize::MAX,
                fail_write: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
            }),
            spool.begin(),
        );
        let mut recorder = ReplayRecorder::with_writer(
            writer,
            "mirror-overflow".into(),
            robin_engine::mission_assets::MissionAssetDescriptor::built_in(
                "mirror-overflow",
                "mirror-overflow",
                "mirror-overflow",
            )
            .unwrap(),
            3,
            Default::default(),
            &Default::default(),
        )
        .expect("mirror cap must not fail recording start");
        for ordinal in 0..40u32 {
            assert!(recorder.write_frame(
                ordinal,
                ordinal,
                ordinal + 1,
                robin_engine::engine::SimulationFrameInput {
                    run_hourglass: true,
                    ..Default::default()
                },
                Vec::new(),
                None,
            ));
        }
        recorder
            .flush()
            .expect("primary flush must succeed after mirror overflow");
        let primary = primary_bytes.lock().unwrap().clone();
        assert!(
            primary.len() > 4096,
            "primary must keep receiving frames past the mirror cap, got {}",
            primary.len()
        );
        let parsed = robin_engine::replay::ReplayData::from_reader(std::io::Cursor::new(primary));
        assert_eq!(parsed.unwrap().frame_count(), 40);
        let snapshot_error = spool.snapshot().unwrap_err();
        assert!(
            snapshot_error.contains("bounded spool limit"),
            "spool must report its cap as the unavailability reason: {snapshot_error}"
        );
    }

    #[test]
    fn headless_and_debug_mission_start_paths_are_independently_tainted() {
        assert!(mission_start_input_taints(false, false, false).is_empty());
        assert_eq!(
            mission_start_input_taints(true, false, false),
            BTreeSet::from([InputTaintKind::HeadlessAutomation])
        );
        assert_eq!(
            mission_start_input_taints(false, true, false),
            BTreeSet::from([InputTaintKind::DebugInputInjection])
        );
        assert_eq!(
            mission_start_input_taints(true, true, false),
            BTreeSet::from([
                InputTaintKind::HeadlessAutomation,
                InputTaintKind::DebugInputInjection,
            ])
        );
    }

    #[test]
    fn tee_never_publishes_primary_write_or_flush_failures() {
        let service = crate::replay_service::ReplayService::default();
        let primary_bytes = Arc::new(Mutex::new(Vec::new()));
        let mut tee = TeeWriter {
            primary: Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: usize::MAX,
                fail_write: Arc::new(AtomicBool::new(true)),
                fail_flush: Arc::new(AtomicBool::new(false)),
            }),
            mirror: service.begin_recording(),
            skip_mirror_header: false,
            mirror_unavailable: false,
        };
        assert!(tee.write_all(b"rejected\n").is_err());
        let error = service.snapshot_bytes().unwrap_err();
        assert!(error.contains("primary replay write failed"), "{error}");
        assert!(
            primary_bytes
                .lock()
                .expect("controlled replay primary poisoned")
                .is_empty()
        );

        let mut tee = TeeWriter {
            primary: Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: 0,
                fail_write: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
            }),
            mirror: service.begin_recording(),
            skip_mirror_header: false,
            mirror_unavailable: false,
        };
        assert!(tee.write_all(b"zero progress\n").is_err());
        let error = service.snapshot_bytes().unwrap_err();
        assert!(error.contains("made no progress"), "{error}");
        assert!(
            primary_bytes
                .lock()
                .expect("controlled replay primary poisoned")
                .is_empty()
        );

        let mut tee = TeeWriter {
            primary: Box::new(ControlledPrimary {
                bytes: Arc::clone(&primary_bytes),
                max_write: usize::MAX,
                fail_write: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(true)),
            }),
            mirror: service.begin_recording(),
            skip_mirror_header: false,
            mirror_unavailable: false,
        };
        tee.write_all(b"accepted by primary\n").unwrap();
        assert!(tee.flush().is_err());
        assert_eq!(
            primary_bytes
                .lock()
                .expect("controlled replay primary poisoned")
                .as_slice(),
            b"accepted by primary\n"
        );
        let error = service.snapshot_bytes().unwrap_err();
        assert!(error.contains("primary replay flush failed"), "{error}");
        // The mirror stays poisoned and unavailable; once the primary flush
        // succeeds again the tee no longer fails on the mirror's behalf.
        tee.flush().unwrap();
        assert!(tee.mirror_unavailable);
        assert!(
            service
                .snapshot_bytes()
                .unwrap_err()
                .contains("primary replay flush failed"),
            "poisoned mirror must not become available again"
        );
    }

    #[test]
    fn restart_evidence_is_local_to_the_run_arguments() {
        let launch = crate::main_entry::MissionRequest::default();
        assert!(!launch.mission_restart);
        assert!(mission_start_input_taints(false, false, launch.mission_restart).is_empty());
        let restarting = launch.restarting();
        assert!(restarting.mission_restart);
        assert_eq!(
            mission_start_input_taints(false, false, restarting.mission_restart),
            BTreeSet::from([InputTaintKind::MissionRestart])
        );
        // The evidence belongs to one reconstruction only.
        assert!(!restarting.after_attempt().mission_restart);
        assert!(!crate::main_entry::MissionRequest::default().mission_restart);
        // Configuration files cannot supply internal restart evidence.
        let decoded: crate::main_entry::MissionRequest =
            serde_json::from_str(r#"{"mission-restart":true}"#).unwrap();
        assert!(!decoded.mission_restart);
    }

    #[test]
    fn every_live_peer_records_the_same_canonical_replay_path() {
        assert!(should_record_local_replay(false, false));
        assert!(!should_record_local_replay(true, false));
        assert!(!should_record_local_replay(false, true));
    }

    #[test]
    fn browser_mp_client_does_not_record() {
        // The gated cell: wasm + multiplayer + joining client (seat not HOST).
        assert!(!browser_recording_allowed(true, true, false));
        // Wasm multiplayer host is record-allowed by policy (browsers cannot
        // host today, so this cell is unreachable in production).
        assert!(browser_recording_allowed(true, true, true));
        // Browser single-player still records.
        assert!(browser_recording_allowed(true, false, true));
        assert!(browser_recording_allowed(true, false, false));
        // Native everything is unaffected, including the native multiplayer
        // client's diagnostic recording.
        assert!(browser_recording_allowed(false, true, false));
        assert!(browser_recording_allowed(false, true, true));
        assert!(browser_recording_allowed(false, false, false));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn default_replay_path_uses_three_digit_milliseconds() {
        let path = std::path::PathBuf::from(
            default_replay_path().expect("a test environment with an install root"),
        );
        let name = path
            .file_name()
            .expect("default replay path has a filename")
            .to_str()
            .expect("default replay filename is UTF-8");
        let stem = name
            .strip_suffix(".mission")
            .expect("default replay path uses the mission extension");
        let milliseconds = stem
            .rsplit_once('-')
            .expect("default replay path has a millisecond suffix")
            .1;
        assert_eq!(milliseconds.len(), 3);
        assert!(milliseconds.bytes().all(|byte| byte.is_ascii_digit()));
    }
}
