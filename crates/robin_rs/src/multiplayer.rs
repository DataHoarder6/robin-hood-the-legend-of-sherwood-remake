//! Multiplayer transport — iroh (peer-to-peer QUIC) server / client.
//!
//! The wire-format types ([`robin_engine::multiplayer::NetMsg`], [`NetEvent`], [`NetOutbound`])
//! and protocol constants live in
//! [`robin_engine::multiplayer`] so [`robin_engine::engine_manager::EngineManager`]
//! can route mutations through the rollback-safe path. This module wraps
//! the engine channel bundle in [`NetChannels`] so the channels and their
//! platform-specific [`MultiplayerRuntime`] have one owner and one lifetime.

mod clock;
mod error;

pub use clock::{ClockError, current_epoch_ms, try_current_epoch_ms};
pub use error::{MessageError, MultiplayerError, SharedError};
use robin_engine::multiplayer::NetChannels as EngineNetChannels;
// AssetsDigestSlot is consumed by the native module (multiplayer feature).
#[allow(unused_imports)]
pub(crate) use robin_engine::multiplayer::AssetsDigestSlot;
pub(crate) use robin_engine::multiplayer::{
    FrameCursor, InitialSnapshot, NetEvent, NetOutbound, STATE_HASH_INTERVAL,
};
use std::ops::Deref;
use std::sync::mpsc::{Receiver, Sender};

pub mod content_identity;

/// Most players one multiplayer session admits, host included. Browser join
/// tickets and the native host both bound `expected_players` by it.
pub const MAX_MULTIPLAYER_PLAYERS: u32 = 5;

// The one feature gate of the transport: `enabled.rs` mounts the iroh
// server/client (native) or relay client (browser); `disabled.rs` provides the
// same names as inert stand-ins.
/// Durable evidence for a session that stopped: see [`diagnostics`].
#[path = "multiplayer/diagnostics.rs"]
pub(crate) mod diagnostics;
#[cfg(feature = "multiplayer")]
#[path = "multiplayer/enabled.rs"]
mod transport;
#[cfg(not(feature = "multiplayer"))]
#[path = "multiplayer/disabled.rs"]
mod transport;
pub use transport::*;

/// Game-loop channels coupled to the runtime that services them.
///
/// Field order is intentional: the engine channel senders are dropped before
/// the runtime, then runtime shutdown joins workers after their channel ends
/// have closed.
pub struct NetChannels {
    channels: EngineNetChannels,
    runtime: Option<MultiplayerRuntime>,
}

impl NetChannels {
    /// Build an unattached channel bundle. The caller must attach the runtime
    /// returned by [`start_server_in_campaign`] or [`connect_client`] before publishing the
    /// bundle to the game loop.
    pub fn new() -> (
        Self,
        Sender<NetEvent>,
        Receiver<NetOutbound>,
        FrameCursor,
        InitialSnapshot,
    ) {
        let (channels, incoming_tx, outgoing_rx, frame_cursor, initial_snapshot) =
            EngineNetChannels::new();
        (
            Self {
                channels,
                runtime: None,
            },
            incoming_tx,
            outgoing_rx,
            frame_cursor,
            initial_snapshot,
        )
    }

    /// Couple the channel bundle to its transport owner.
    ///
    /// The conversion stays inside `map`: without the `multiplayer` feature
    /// `MultiplayerRuntime` is uninhabited, so `Some(runtime.into())` never
    /// returns and rustc lints it unreachable.
    #[allow(clippy::unnecessary_map_on_constructor)]
    pub fn attach_runtime(&mut self, runtime: impl Into<MultiplayerRuntime>) {
        assert!(
            self.runtime.is_none(),
            "multiplayer channels already have an attached runtime"
        );
        self.runtime = Some(runtime).map(Into::into);
    }

    /// Explicitly stop and detach the transport. Drop performs the same work.
    pub fn shutdown(&mut self) {
        if let Some(mut runtime) = self.runtime.take() {
            runtime.shutdown();
        }
    }

    /// Retain the authenticated host session/seat roster when this mission's
    /// transport shuts down. Clients require no explicit flag: their durable
    /// browser owner or process-held native key reclaims the retained seat.
    pub(crate) fn preserve_session_for_next_mission(&mut self) {
        if let Some(runtime) = self.runtime.as_mut() {
            runtime.preserve_session_for_next_mission();
        }
    }

    /// The host's stable dial address. `None` on a client, which dials rather
    /// than being dialled, and on an unattached bundle.
    pub(crate) fn connect_string(&self) -> Option<String> {
        self.runtime.as_ref()?.connect_string()
    }

    /// Seats whose acknowledgement the host's pending snapshot-transition
    /// commit still waits for. A client's commit waits for no seat, so this is
    /// empty there.
    pub(crate) fn transition_awaiting_seats(&self) -> Vec<u8> {
        self.runtime
            .as_ref()
            .and_then(MultiplayerRuntime::transition_awaiting_seats)
            .unwrap_or_default()
    }
}

impl Deref for NetChannels {
    type Target = EngineNetChannels;

    fn deref(&self) -> &Self::Target {
        &self.channels
    }
}

#[cfg(all(test, feature = "multiplayer", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::distributed_mod::DistributedModPackage;
    use crate::multiplayer::native::{
        HostedModContent, connect_client, connect_client_with_key, start_server_with_key,
    };
    use robin_engine::multiplayer::new_frame_cursor;
    use robin_engine::player_command::{PlayerCommand, PlayerId, PlayerInput};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn start_owned_server() -> (NetChannels, String) {
        let (mut channels, server_channels) = NetChannels::new_server();
        let handle = start_server_with_key(
            iroh::SecretKey::generate(),
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "Dem_Lei_MP".into(),
                mission_seed: 42,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: Some("en-US".into()),
                expected_players: 1,
                browser_join_enabled: false,
            },
            server_channels,
            None,
        )
        .expect("start server on an ephemeral iroh identity");
        let connect_string = handle.connect_string();
        channels.attach_runtime(handle);
        (channels, connect_string)
    }

    #[test]
    fn state_reports_the_hosts_dial_address() {
        use robin_engine::game_operation::GameCode;

        let (channels, connect_string) = start_owned_server();
        let mut transport = crate::host::HostTransport::default();
        transport.install_session(
            channels,
            PlayerId::HOST,
            "Dem_Lei_MP".into(),
            42,
            robin_engine::engine::SimConfig::default(),
            Some("en-US".into()),
        );
        let (engine, assets) = robin_engine::test_support::fresh_engine();
        let state = crate::http_server::diagnostics::snapshot_state(
            &engine,
            &assets,
            None,
            Some(&transport),
            Some(crate::http_server::SessionFacts {
                admission: crate::game_session::MultiplayerAdmission::HostWaitingForBegin,
                begin_sim_frame: None,
                last_compared_hash_frame: None,
                desync_count: 0,
                final_operation: GameCode::LevelInProgress,
            }),
        );
        assert_eq!(state["multiplayer"]["connect_string"], connect_string);
        assert_eq!(state["multiplayer"]["local_seat"], serde_json::json!(0));
    }

    #[test]
    fn dropping_owned_runtime_joins_workers() {
        let (channels, _connect_string) = start_owned_server();
        let (done_tx, done_rx) = channel();

        let shutdown_thread = std::thread::spawn(move || {
            drop(channels);
            done_tx.send(()).expect("report completed shutdown");
        });

        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("runtime drop must close the endpoint and join its workers");
        shutdown_thread
            .join()
            .expect("runtime shutdown test worker must not panic");
    }

    #[test]
    fn server_client_input_roundtrip() {
        // Server side.
        let (server_in_tx, server_in_rx) = channel::<NetEvent>();
        let (server_out_tx, server_out_rx) = channel::<NetOutbound>();
        let server_cursor = new_frame_cursor();
        let server_snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let expected_config = robin_engine::engine::SimConfig {
            amount_of_speaking: 9,
            ..Default::default()
        };
        let _server = start_server_with_key(
            iroh::SecretKey::generate(),
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "Dem_Lei_MP".into(),
                mission_seed: 42,
                sim_config: expected_config,
                speech_timing_locale: Some("en-US".into()),
                expected_players: 2,
                browser_join_enabled: false,
            },
            ServerChannels {
                incoming_tx: server_in_tx,
                outgoing_rx: server_out_rx,
                frame_cursor: server_cursor,
                initial_snapshot: server_snapshot,
                initial_snapshot_signal: Default::default(),
                assets_digest: std::sync::Arc::new(std::sync::Mutex::new(None)),
                session_seats: Default::default(),
            },
            None,
        )
        .expect("start_server");
        let addr = _server.connect_string();

        // Client side.
        let (client_in_tx, client_in_rx) = channel::<NetEvent>();
        let (client_out_tx, client_out_rx) = channel::<NetOutbound>();
        let _client = connect_client(&addr, "alice".into(), client_in_tx, client_out_rx)
            .expect("connect_client");
        let session = _client
            .session_metadata()
            .expect("complete Welcome publication");
        assert_eq!(session.seat, PlayerId(1));
        assert_eq!(session.mission_id, "Dem_Lei_MP");
        assert_eq!(session.mission_seed, 42);
        assert_eq!(session.sim_config, expected_config);
        assert_eq!(session.speech_timing_locale.as_deref(), Some("en-US"));
        assert_eq!(session.session_id, _server.session_id());
        assert!(session.admitted_content.is_none());

        let assigned = loop {
            match client_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::AssignedLocalSeat(p)) => break p,
                Ok(NetEvent::Note(_)) => continue,
                Ok(other) => panic!("unexpected pre-handshake event {other:?}"),
                Err(e) => panic!("timeout waiting for AssignedLocalSeat: {e}"),
            }
        };
        assert_eq!(assigned, PlayerId(1));

        server_out_tx
            .send(NetOutbound::ReadyToSim { frame: 0 })
            .unwrap();
        client_out_tx
            .send(NetOutbound::ReadyToSim { frame: 0 })
            .unwrap();
        let mut saw_join = false;
        for _ in 0..16 {
            match server_in_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(NetEvent::Input { input, .. }) => {
                    if let PlayerCommand::ConnectSeat {
                        player_id,
                        ref nickname,
                        ..
                    } = input.command
                        && player_id == PlayerId(1)
                        && nickname == "alice"
                    {
                        saw_join = true;
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            saw_join,
            "server should have folded a ConnectSeat for the new client"
        );

        client_out_tx
            .send(NetOutbound::Input {
                origin_frame: 0,
                command: PlayerCommand::CrouchDown,
            })
            .unwrap();

        let (server_input, server_target) = loop {
            match server_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::Input {
                    input,
                    target_frame,
                    ..
                }) if matches!(input.command, PlayerCommand::CrouchDown) => {
                    break (input, target_frame);
                }
                Ok(_) => continue,
                Err(e) => panic!("timeout waiting for server-side input echo: {e}"),
            }
        };
        assert_eq!(server_input.player_id, PlayerId(1));
        assert_eq!(server_target, INPUT_DELAY_FRAMES);

        let client_seen = loop {
            match client_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::Input { input, .. })
                    if matches!(input.command, PlayerCommand::CrouchDown) =>
                {
                    break input;
                }
                Ok(_) => continue,
                Err(e) => panic!("timeout waiting for client-side input echo: {e}"),
            }
        };
        assert_eq!(client_seen.player_id, PlayerId(1));

        let _ = (PlayerInput::new(PlayerId(0), PlayerCommand::CrouchDown),);
    }

    /// Content-hosting server for possession-proof tests. The returned
    /// outbound sender must stay alive for the server's outgoing pump.
    fn start_hosted_content_test_server(
        encoded: Vec<u8>,
    ) -> (
        crate::multiplayer::native::ServerHandle,
        Sender<NetOutbound>,
        Receiver<NetEvent>,
    ) {
        let hosted = HostedModContent::from_encoded(encoded).expect("hosted content");
        let (server_in_tx, server_in_rx) = channel::<NetEvent>();
        let (server_out_tx, server_out_rx) = channel::<NetOutbound>();
        let server_cursor = new_frame_cursor();
        let server_snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let server = start_server_with_key(
            iroh::SecretKey::generate(),
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "TestMission".into(),
                mission_seed: 42,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: None,
                expected_players: 2,
                browser_join_enabled: false,
            },
            ServerChannels {
                incoming_tx: server_in_tx,
                outgoing_rx: server_out_rx,
                frame_cursor: server_cursor,
                initial_snapshot: server_snapshot,
                initial_snapshot_signal: Default::default(),
                assets_digest: Default::default(),
                session_seats: Default::default(),
            },
            Some(hosted),
        )
        .expect("start content server");
        (server, server_out_tx, server_in_rx)
    }

    fn connect_content_test_client(
        server_connect_string: &str,
    ) -> (
        ClientHandle,
        Sender<NetOutbound>,
        Receiver<NetEvent>,
        robin_engine::multiplayer::DistributedModOffer,
    ) {
        let (in_tx, in_rx) = channel::<NetEvent>();
        let (out_tx, out_rx) = channel::<NetOutbound>();
        let client = connect_client_with_key(
            iroh::SecretKey::generate(),
            server_connect_string,
            "alice".into(),
            in_tx,
            out_rx,
        )
        .expect("connect through content prelude");
        let offer = client
            .content_offer()
            .expect("content offer before Welcome");
        (client, out_tx, in_rx, offer)
    }

    /// A possession rejection surfaces as the client's admission startup
    /// error and never as an admitted session. The server's typed
    /// `ContentMismatch` also attempts a wire `Reject`, but the connection
    /// is dropped as the handler returns, so the client reliably observes
    /// the admission failure (often as connection lost) rather than the
    /// reason text; the absence of a session and seat is the guarantee.
    fn await_possession_rejection(client: &ClientHandle) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(error) = client.startup_error() {
                let message = error.to_string();
                assert!(
                    message.contains("admission failed"),
                    "rejection must fail content admission: {message}"
                );
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out awaiting possession rejection; session_metadata={:?}",
                client.session_metadata()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn test_encoded_package() -> (Vec<u8>, [u8; 32]) {
        let package = test_distributed_mod();
        let encoded = package.package.encode().expect("encode test full mod");
        let hash = package.package.manifest.full_mod_sha256;
        (encoded, hash)
    }

    #[test]
    fn fake_client_resume_offset_lie_rejected() {
        // The verified hole: claim the complete package is already cached
        // (resume at len) and answer ContentReady without ever downloading.
        let (encoded, expected_hash) = test_encoded_package();
        let (server, _server_out, server_in_rx) = start_hosted_content_test_server(encoded.clone());
        let (mut client, out_tx, _in_rx, _offer) =
            connect_content_test_client(&server.connect_string());
        out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: encoded.len() as u64,
                },
            ))
            .expect("lie: complete package already cached");
        out_tx
            .send(NetOutbound::ContentReady {
                full_mod_sha256: expected_hash,
                possession_proof: [0; 32],
            })
            .expect("lie: ready without bytes");
        await_possession_rejection(&client);
        assert!(client.session_metadata().is_none(), "no seat without proof");
        assert!(
            server_in_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "the lie must not allocate or announce a gameplay seat"
        );
        client.shutdown();
    }

    #[test]
    fn forged_proof_rejected() {
        // A proof computed over the wrong bytes (correct nonce, forged
        // package) must not seat the peer either.
        let (encoded, expected_hash) = test_encoded_package();
        let (server, _server_out, server_in_rx) = start_hosted_content_test_server(encoded.clone());
        let (mut client, out_tx, _in_rx, offer) =
            connect_content_test_client(&server.connect_string());
        out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: 0,
                },
            ))
            .expect("request full download");
        out_tx
            .send(NetOutbound::ContentReady {
                full_mod_sha256: expected_hash,
                possession_proof: robin_engine::multiplayer::content_possession_proof(
                    &offer.possession_nonce,
                    b"forged package bytes",
                ),
            })
            .expect("ready with forged proof");
        await_possession_rejection(&client);
        assert!(client.session_metadata().is_none());
        assert!(
            server_in_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "a forged proof must not allocate a seat"
        );
        client.shutdown();
    }

    #[test]
    fn honest_full_download_proof_accepted() {
        let (encoded, expected_hash) = test_encoded_package();
        let (server, _server_out, server_in_rx) = start_hosted_content_test_server(encoded.clone());
        let (mut client, out_tx, in_rx, offer) =
            connect_content_test_client(&server.connect_string());
        out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: 0,
                },
            ))
            .expect("request full download");
        let mut downloaded = Vec::new();
        while downloaded.len() < encoded.len() {
            match in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::ContentOffer(_)) => continue,
                Ok(NetEvent::ContentChunk(robin_engine::multiplayer::ContentChunk {
                    bytes,
                    ..
                })) => downloaded.extend_from_slice(&bytes),
                Ok(other) => panic!("unexpected pre-admission event {other:?}"),
                Err(error) => panic!("content transfer timed out: {error}"),
            }
        }
        assert_eq!(downloaded, encoded);
        out_tx
            .send(NetOutbound::ContentPrepared {
                full_mod_sha256: expected_hash,
                possession_proof: robin_engine::multiplayer::content_possession_proof(
                    &offer.possession_nonce,
                    &encoded,
                ),
            })
            .expect("prepared with honest proof");
        loop {
            match in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::Note(note)) if note.contains("without joining a gameplay seat") => {
                    break;
                }
                Ok(_) => continue,
                Err(error) => panic!("prepared acknowledgement timed out: {error}"),
            }
        }
        assert!(client.session_metadata().is_none());
        assert!(
            server_in_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "content preflight must not allocate a seat"
        );
        client.shutdown();
    }

    #[test]
    fn honest_resume_proof_accepted() {
        // Resume at len with an honest proof over the cached exact bytes:
        // no transfer, Welcome and seat follow.
        let (encoded, expected_hash) = test_encoded_package();
        let (server, _server_out, _server_in_rx) =
            start_hosted_content_test_server(encoded.clone());
        let (mut client, out_tx, in_rx, offer) =
            connect_content_test_client(&server.connect_string());
        assert!(matches!(
            in_rx.recv_timeout(Duration::from_secs(2)),
            Ok(NetEvent::ContentOffer(seen)) if seen == offer
        ));
        out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: encoded.len() as u64,
                },
            ))
            .expect("resume from exact complete package");
        out_tx
            .send(NetOutbound::ContentReady {
                full_mod_sha256: expected_hash,
                possession_proof: robin_engine::multiplayer::content_possession_proof(
                    &offer.possession_nonce,
                    &encoded,
                ),
            })
            .expect("exact cached content ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while client.session_metadata().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            client
                .session_metadata()
                .expect("admitted Welcome")
                .mission_id,
            "TestMission"
        );
        assert!(matches!(
            in_rx.recv_timeout(Duration::from_secs(2)),
            Ok(NetEvent::AssignedLocalSeat(PlayerId(1))) | Ok(NetEvent::MissionConfig { .. })
        ));
        client.shutdown();
    }

    #[test]
    fn proof_bound_to_nonce() {
        // A proof captured from one offer must not replay against the next
        // offer's fresh nonce.
        let (encoded, expected_hash) = test_encoded_package();
        let (server, _server_out, server_in_rx) = start_hosted_content_test_server(encoded.clone());
        let (mut first, first_out, first_in, first_offer) =
            connect_content_test_client(&server.connect_string());
        let captured_proof = robin_engine::multiplayer::content_possession_proof(
            &first_offer.possession_nonce,
            &encoded,
        );
        first_out
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: encoded.len() as u64,
                },
            ))
            .expect("first offer resume");
        first_out
            .send(NetOutbound::ContentPrepared {
                full_mod_sha256: expected_hash,
                possession_proof: captured_proof,
            })
            .expect("first offer prepared");
        loop {
            match first_in.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::Note(note)) if note.contains("without joining a gameplay seat") => {
                    break;
                }
                Ok(_) => continue,
                Err(error) => panic!("first prepared acknowledgement timed out: {error}"),
            }
        }
        first.shutdown();

        let (mut second, second_out, _second_in, second_offer) =
            connect_content_test_client(&server.connect_string());
        assert_ne!(
            second_offer.possession_nonce, first_offer.possession_nonce,
            "each offer must carry a fresh nonce"
        );
        second_out
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: encoded.len() as u64,
                },
            ))
            .expect("second offer resume");
        second_out
            .send(NetOutbound::ContentReady {
                full_mod_sha256: expected_hash,
                possession_proof: captured_proof,
            })
            .expect("replay yesterday's proof");
        await_possession_rejection(&second);
        assert!(second.session_metadata().is_none());
        assert!(
            server_in_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "a replayed proof must not allocate a seat"
        );
        second.shutdown();
    }

    #[test]
    fn host_content_preflight_uses_no_seat_then_exact_resume_reconnects() {
        let package = test_distributed_mod();
        let encoded = package.package.encode().expect("encode test full mod");
        let expected_hash = package.package.manifest.full_mod_sha256;
        let hosted = HostedModContent::from_encoded(encoded.clone()).expect("hosted content");

        let (server_in_tx, server_in_rx) = channel::<NetEvent>();
        let (_server_out_tx, server_out_rx) = channel::<NetOutbound>();
        let server_key = iroh::SecretKey::generate();
        let server_cursor = new_frame_cursor();
        let server_snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let _server = start_server_with_key(
            server_key,
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "TestMission".into(),
                mission_seed: 42,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: None,
                expected_players: 2,
                browser_join_enabled: false,
            },
            ServerChannels {
                incoming_tx: server_in_tx,
                outgoing_rx: server_out_rx,
                frame_cursor: server_cursor,
                initial_snapshot: server_snapshot,
                initial_snapshot_signal: Default::default(),
                assets_digest: std::sync::Arc::new(std::sync::Mutex::new(None)),
                session_seats: Default::default(),
            },
            Some(hosted),
        )
        .expect("start content server");

        let client_key = iroh::SecretKey::generate();
        let (client_in_tx, client_in_rx) = channel::<NetEvent>();
        let (client_out_tx, client_out_rx) = channel::<NetOutbound>();
        let mut client = connect_client_with_key(
            client_key.clone(),
            _server.connect_string(),
            "alice".into(),
            client_in_tx,
            client_out_rx,
        )
        .expect("connect through content prelude");
        let offer = client
            .content_offer()
            .expect("content offer before Welcome");
        assert_eq!(offer.full_mod_sha256, expected_hash);
        assert!(client.session_metadata().is_none());
        assert!(matches!(
            client_in_rx.recv_timeout(Duration::from_secs(2)),
            Ok(NetEvent::ContentOffer(seen)) if seen == offer
        ));

        client_out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: 0,
                },
            ))
            .expect("accept exact content");
        let mut downloaded = Vec::new();
        while downloaded.len() < encoded.len() {
            match client_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::ContentChunk(robin_engine::multiplayer::ContentChunk {
                    full_mod_sha256,
                    offset,
                    total_bytes,
                    bytes,
                })) => {
                    assert_eq!(full_mod_sha256, expected_hash);
                    assert_eq!(offset as usize, downloaded.len());
                    assert_eq!(total_bytes as usize, encoded.len());
                    downloaded.extend_from_slice(&bytes);
                }
                Ok(other) => panic!("unexpected pre-admission event {other:?}"),
                Err(error) => panic!("content transfer timed out: {error}"),
            }
        }
        assert_eq!(downloaded, encoded);
        DistributedModPackage::decode(&downloaded).expect("downloaded exact package validates");
        assert!(
            client.session_metadata().is_none(),
            "Welcome must still be gated"
        );

        client_out_tx
            .send(NetOutbound::ContentPrepared {
                full_mod_sha256: expected_hash,
                possession_proof: robin_engine::multiplayer::content_possession_proof(
                    &offer.possession_nonce,
                    &encoded,
                ),
            })
            .expect("verified content prepared without a seat");
        assert!(matches!(
            client_in_rx.recv_timeout(Duration::from_secs(2)),
            Ok(NetEvent::Note(note)) if note.contains("without joining a gameplay seat")
        ));
        assert!(client.session_metadata().is_none());
        client.shutdown();

        assert!(
            server_in_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "content preflight must not allocate or announce a gameplay seat"
        );

        let (join_in_tx, join_in_rx) = channel::<NetEvent>();
        let (join_out_tx, join_out_rx) = channel::<NetOutbound>();
        let join = connect_client_with_key(
            client_key,
            _server.connect_string(),
            "alice".into(),
            join_in_tx,
            join_out_rx,
        )
        .expect("reconnect after exact content preflight");
        // Equality ignores the per-offer nonce; the new nonce is answered
        // below with a fresh proof over the exact bytes.
        let seen_offer = match join_in_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(NetEvent::ContentOffer(seen)) => seen,
            other => panic!("expected content offer on reconnect, got {other:?}"),
        };
        assert_eq!(seen_offer, offer);
        join_out_tx
            .send(NetOutbound::ContentRequest(
                robin_engine::multiplayer::ContentRequest {
                    full_mod_sha256: expected_hash,
                    resume_offset: encoded.len() as u64,
                },
            ))
            .expect("resume from exact complete package");
        join_out_tx
            .send(NetOutbound::ContentReady {
                full_mod_sha256: expected_hash,
                possession_proof: robin_engine::multiplayer::content_possession_proof(
                    &seen_offer.possession_nonce,
                    &encoded,
                ),
            })
            .expect("exact mounted content ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while join.session_metadata().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            join.session_metadata()
                .expect("admitted Welcome")
                .mission_id,
            "TestMission"
        );
        assert!(matches!(
            join_in_rx.recv_timeout(Duration::from_secs(2)),
            Ok(NetEvent::AssignedLocalSeat(PlayerId(1))) | Ok(NetEvent::MissionConfig { .. })
        ));
    }

    fn test_distributed_mod() -> crate::distributed_mod::ValidatedDistributedMod {
        use std::io::{Cursor, Write};

        let mut rhm = Vec::new();
        rhm.extend_from_slice(b"DUTY");
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&2u32.to_le_bytes());
        rhm.extend_from_slice(b"FOOT");
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&4u32.to_le_bytes());
        rhm.extend_from_slice(&0u32.to_le_bytes());
        rhm.extend_from_slice(&5u32.to_le_bytes());
        rhm.extend_from_slice(&7u16.to_le_bytes());
        rhm.extend_from_slice(b"TestMap");
        rhm.extend_from_slice(&0u32.to_le_bytes());

        let cursor = Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(cursor);
        zip.start_file(
            "Data/Levels/TestMission.rhm",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(&rhm).unwrap();
        zip.start_file(
            "Data/Levels/TestMap.rhp",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"map-art-audio-text-fixture").unwrap();
        let mission_archive = zip.finish().unwrap().into_inner();
        DistributedModPackage::build(
            "test-mod".into(),
            "Test Mod".into(),
            "Test Author".into(),
            "1".into(),
            "https://example.invalid/test".into(),
            "CC0-1.0".into(),
            "TestMission".into(),
            "Data/Levels/TestMission.rhm".into(),
            "TestMap".into(),
            false,
            mission_archive,
            None,
        )
        .expect("build test full mod")
    }

    #[test]
    fn server_releases_begin_only_after_snapshot_and_both_ready_messages() {
        // connect_client derives its identity from ROBINHOOD_INSTALL_HOME;
        // hold ENV_LOCK so a concurrent env-mutating test cannot swap (or
        // delete) the install home mid-derivation.
        let _guard = crate::install_home::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (server_in_tx, server_in_rx) = channel::<NetEvent>();
        let (server_out_tx, server_out_rx) = channel::<NetOutbound>();
        let server_cursor = new_frame_cursor();
        let server_snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let _server = start_server_with_key(
            iroh::SecretKey::generate(),
            ServerConfig {
                host_nickname: "host".into(),
                mission_id: "Dem_Lei_MP".into(),
                mission_seed: 42,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: Some("en-US".into()),
                expected_players: 2,
                browser_join_enabled: false,
            },
            ServerChannels {
                incoming_tx: server_in_tx,
                outgoing_rx: server_out_rx,
                frame_cursor: server_cursor,
                initial_snapshot: server_snapshot,
                initial_snapshot_signal: Default::default(),
                assets_digest: std::sync::Arc::new(std::sync::Mutex::new(None)),
                session_seats: Default::default(),
            },
            None,
        )
        .expect("start_server");
        let (client_in_tx, client_in_rx) = channel::<NetEvent>();
        let (client_out_tx, client_out_rx) = channel::<NetOutbound>();
        let _client = connect_client(
            _server.connect_string(),
            "alice".into(),
            client_in_tx,
            client_out_rx,
        )
        .expect("connect_client");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "client did not receive seat assignment"
            );
            if matches!(
                client_in_rx.recv_timeout(Duration::from_millis(50)),
                Ok(NetEvent::AssignedLocalSeat(PlayerId(1)))
            ) {
                break;
            }
        }

        server_out_tx
            .send(NetOutbound::InitialSnapshot {
                frame: 0,
                engine_bytes: vec![1, 2, 3, 4],
                assets_digest: [5; 32],
            })
            .expect("publish snapshot");
        let snapshot_deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                std::time::Instant::now() < snapshot_deadline,
                "joining peer did not receive initial snapshot"
            );
            match client_in_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(NetEvent::InitialSnapshot {
                    frame: 0,
                    engine_bytes,
                    assets_digest,
                }) => {
                    assert_eq!(engine_bytes, [1, 2, 3, 4]);
                    assert_eq!(assets_digest, [5; 32]);
                    break;
                }
                Ok(NetEvent::BeginSim { .. }) => {
                    panic!("BeginSim arrived before the joining peer was ready")
                }
                Ok(_) | Err(_) => {}
            }
        }

        client_out_tx
            .send(NetOutbound::ReadyToSim { frame: 0 })
            .expect("peer ready");
        let no_begin_deadline = std::time::Instant::now() + Duration::from_millis(150);
        while std::time::Instant::now() < no_begin_deadline {
            if matches!(
                client_in_rx.recv_timeout(Duration::from_millis(20)),
                Ok(NetEvent::BeginSim { .. })
            ) {
                panic!("BeginSim arrived before the delayed host readiness");
            }
        }

        server_out_tx
            .send(NetOutbound::ReadyToSim { frame: 0 })
            .expect("host ready");
        let server_begin = loop {
            match server_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::BeginSim {
                    frame,
                    start_epoch_ms,
                }) => break (frame, start_epoch_ms),
                Ok(_) => continue,
                Err(error) => panic!("host did not receive BeginSim: {error}"),
            }
        };
        let client_begin = loop {
            match client_in_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::BeginSim {
                    frame,
                    start_epoch_ms,
                }) => break (frame, start_epoch_ms),
                Ok(_) => continue,
                Err(error) => panic!("peer did not receive BeginSim: {error}"),
            }
        };

        assert_eq!(server_begin, client_begin);
        assert_eq!(server_begin.0, 0);
    }
}
