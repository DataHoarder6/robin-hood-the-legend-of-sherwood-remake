//! Native client transport tests: server-to-client wire handling through the
//! shared session handler, outbound gameplay validation, and reconnect state.
use super::{ClientTransport, NativeClientTransport};
use crate::multiplayer::MultiplayerError;
use crate::multiplayer::client_protocol::{ReconnectIdentity, validate_reconnect_state};
use crate::multiplayer::client_session::tests::{begin_sim, handle};
use robin_engine::multiplayer::{NetEvent, NetMsg, NetOutbound};
use robin_engine::player_command::PlayerId;

/// A host that finishes its stream cleanly at a frame boundary (no `Reject`)
/// is a transport drop. The client publishes `Disconnected` and reconnects.
#[test]
fn clean_host_stream_close_reconnects() {
    host_stream_close(false);
}

#[test]
fn committed_transition_keeps_ingress_alive_without_reconnecting() {
    host_stream_close(true);
}

fn host_stream_close(commit_transition: bool) {
    use crate::multiplayer::InboundFramePolicy;
    use crate::multiplayer::framing::{read_frame, write_frame};
    use crate::multiplayer::identity::GAME_ALPN;
    use std::time::{Duration, Instant};

    let (connect_tx, connect_rx) = std::sync::mpsc::channel::<String>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    // The fake host runs on its own thread with a current-thread runtime so
    // it keeps making progress while this thread blocks on client events.
    let host = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fake host runtime");
        runtime.block_on(async move {
            // This exercises stream reconnection, not public relay discovery.
            // Publish the bound loopback socket so reconnect does not depend on
            // an address snapshot acquired during asynchronous NAT discovery.
            let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .secret_key(iroh::SecretKey::generate())
                .alpns(vec![GAME_ALPN.to_vec()])
                .clear_ip_transports()
                .bind_addr("127.0.0.1:0")
                .expect("loopback bind address")
                .bind()
                .await
                .expect("bind fake host endpoint");
            let address = iroh::EndpointAddr::new(endpoint.id()).with_ip_addr(
                endpoint
                    .bound_sockets()
                    .into_iter()
                    .find(|socket| socket.is_ipv4())
                    .expect("bound IPv4 socket"),
            );
            connect_tx
                .send(serde_json::to_string(&address).unwrap())
                .expect("publish fake host address");
            let welcome = || NetMsg::Welcome {
                your_seat: PlayerId(1),
                mission_id: "Dem_Lei_MP".into(),
                mission_seed: 7,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: None,
                host_nickname: "host".into(),
                session_id: robin_engine::multiplayer::MultiplayerSessionId([6; 32]),
            };
            let mut streams = Vec::new();
            for attempt in 0..if commit_transition { 1 } else { 2 } {
                let incoming = endpoint.accept().await.expect("client connection");
                let conn = incoming.await.expect("client QUIC handshake");
                let (mut send, mut recv) = conn.accept_bi().await.expect("client game stream");
                let hello = read_frame(&mut recv, InboundFramePolicy::ClientHello)
                    .await
                    .expect("read Hello");
                assert!(
                    matches!(hello, Some(NetMsg::Hello { .. })),
                    "attempt {attempt}: {hello:?}"
                );
                write_frame(&mut send, &welcome())
                    .await
                    .expect("write Welcome");
                if attempt == 0 {
                    if commit_transition {
                        write_frame(
                            &mut send,
                            &NetMsg::CommitSnapshotTransition {
                                id: robin_engine::multiplayer::SnapshotTransitionId {
                                    session_id: robin_engine::multiplayer::MultiplayerSessionId(
                                        [6; 32],
                                    ),
                                    sequence: 1,
                                },
                            },
                        )
                        .await
                        .expect("write transition commit");
                    }
                    // A clean FIN at a frame boundary while the connection stays open.
                    send.finish().expect("finish host stream");
                }
                streams.push((conn, send, recv));
            }
            // Hold both connections until the client has observed the reconnect.
            let _ = done_rx.await;
            drop(streams);
            endpoint.close().await;
        });
    });
    let connect = connect_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("fake host address");

    let (client_in_tx, client_in_rx) = std::sync::mpsc::channel();
    let (_client_out_tx, client_out_rx) = std::sync::mpsc::channel();
    let mut client = super::connect_client_with_key(
        iroh::SecretKey::generate(),
        connect,
        "alice".into(),
        client_in_tx,
        client_out_rx,
    )
    .expect("connect to fake host");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut observed = Vec::new();
    let mut disconnected = false;
    loop {
        let event = client_in_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!(
                    "no reconnect after a clean host stream close: {error}; observed {observed:?}"
                )
            });
        match &event {
            NetEvent::CommitSnapshotTransition { .. } if commit_transition => {
                // Longer than the reconnect backoff: no disconnect, retry, or
                // closed ingress may race the game's consumption of this commit.
                assert!(matches!(
                    client_in_rx.recv_timeout(Duration::from_millis(1200)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ));
                break;
            }
            NetEvent::Disconnected => {
                assert!(!commit_transition, "a committed handoff must not reconnect");
                disconnected = true;
            }
            NetEvent::Reconnected => {
                assert!(disconnected, "Reconnected before Disconnected");
                break;
            }
            NetEvent::Fatal(error) => panic!("clean host stream close ended the session: {error}"),
            _ => {}
        }
        observed.push(format!("{event:?}"));
    }
    client.shutdown();
    let _ = done_tx.send(());
    host.join().expect("fake host task");
}

fn client_gameplay_wire_msg(outgoing: NetOutbound) -> Result<NetMsg, MultiplayerError> {
    Ok(crate::multiplayer::client_outgoing::prepare(outgoing)?)
}

#[test]
fn begin_sim_requires_a_live_local_receiver() {
    let (tx, rx) = std::sync::mpsc::channel();
    drop(rx);
    assert!(
        handle(&tx, begin_sim())
            .unwrap_err()
            .to_string()
            .contains("channel is closed")
    );
}

fn offer() -> robin_engine::multiplayer::DistributedModOffer {
    robin_engine::multiplayer::DistributedModOffer {
        schema_version: 1,
        full_mod_sha256: [1; 32],
        spellforge_package_sha256: None,
        spellforge_vm_abi: None,
        encoded_bytes: 1,
        mission_basename: "Mission".into(),
        mission_rhm_entry: "Data/Levels/Mission.rhm".into(),
        map_filename: "Mission".into(),
        title: "Mission".into(),
        claimed_author: "Author".into(),
        version: "1".into(),
        source_url: "https://example.invalid".into(),
        license: "CC0-1.0".into(),
        host_endpoint_id: "endpoint-key".into(),
    }
}

#[test]
fn native_gameplay_rejects_late_content_and_opening_messages() {
    let (incoming_tx, incoming_rx) = std::sync::mpsc::channel();
    assert!(
        handle(&incoming_tx, NetMsg::ContentOffer { offer: offer() })
            .unwrap_err()
            .to_string()
            .contains("invalid session message")
    );
    assert!(
        handle(
            &incoming_tx,
            NetMsg::ContentChunk(robin_engine::multiplayer::ContentChunk {
                full_mod_sha256: [1; 32],
                offset: 0,
                total_bytes: 1,
                bytes: vec![0],
            }),
        )
        .is_err()
    );
    assert!(
        handle(
            &incoming_tx,
            NetMsg::Reject {
                reason: "session revoked".into(),
            },
        )
        .unwrap_err()
        .to_string()
        .contains("session revoked")
    );
    assert!(
        handle(
            &incoming_tx,
            NetMsg::Welcome {
                your_seat: PlayerId(1),
                mission_id: "late".into(),
                mission_seed: 1,
                sim_config: robin_engine::engine::SimConfig::default(),
                speech_timing_locale: None,
                host_nickname: "host".into(),
                session_id: robin_engine::multiplayer::MultiplayerSessionId([2; 32]),
            },
        )
        .unwrap_err()
        .to_string()
        .contains("invalid session message")
    );
    assert!(handle(&incoming_tx, NetMsg::Note("legal".into())).is_ok());
    assert!(matches!(
        incoming_rx.recv().unwrap(),
        NetEvent::Note(note) if note == "legal"
    ));
}

#[test]
fn native_gameplay_rejects_host_only_and_late_content_outbound() {
    assert!(
        client_gameplay_wire_msg(NetOutbound::StateHash(
            robin_engine::multiplayer::StateHashReport {
                frame: 1,
                hash: Some(2),
                clock_frame: Some(3),
                ms_until_next_frame: Some(4),
            }
        ))
        .unwrap_err()
        .to_string()
        .contains("host-only")
    );
    assert!(
        client_gameplay_wire_msg(NetOutbound::ContentReady {
            full_mod_sha256: [1; 32],
        })
        .unwrap_err()
        .to_string()
        .contains("after gameplay began")
    );
    assert!(matches!(
        client_gameplay_wire_msg(NetOutbound::ReadyToSim { frame: 7 }).unwrap(),
        NetMsg::ReadyToSim { frame: 7 }
    ));
}

#[test]
fn reconnect_rejects_identity_change_and_adopts_host_context() {
    fn identity(
        seat: PlayerId,
        mission_id: &'static str,
        config: robin_engine::engine::SimConfig,
        speech_timing_locale: Option<&'static str>,
        session: u8,
    ) -> ReconnectIdentity<'static> {
        ReconnectIdentity {
            seat,
            mission_id,
            seed: 7,
            config,
            speech_timing_locale,
            session_id: robin_engine::multiplayer::MultiplayerSessionId([session; 32]),
        }
    }
    let expected = robin_engine::engine::SimConfig::default();
    let admitted = || identity(PlayerId(1), "MissionA", expected, Some("en-US"), 1);

    // Identity: the seat and the session are what the host admitted this
    // client to. A reconnect that changes either is a different admit.
    assert!(
        validate_reconnect_state(
            admitted(),
            identity(PlayerId(2), "MissionA", expected, Some("en-US"), 1),
            None,
        )
        .is_err()
    );
    assert!(
        validate_reconnect_state(
            admitted(),
            identity(PlayerId(1), "MissionA", expected, Some("en-US"), 2),
            None,
        )
        .is_err()
    );

    // Host-authored context: the host rewrites mission, seed, sim config and
    // speech locale when a mission starts, and a reconnect that crosses that
    // boundary must adopt them rather than die (that fatal is why every co-op
    // session ended on the first win or loss).
    assert!(
        validate_reconnect_state(
            admitted(),
            identity(PlayerId(1), "MissionB", expected, Some("en-US"), 1),
            None,
        )
        .is_ok()
    );
    let mut changed = expected;
    changed.amount_of_speaking = 9;
    assert!(
        validate_reconnect_state(
            admitted(),
            identity(PlayerId(1), "MissionA", changed, Some("en-US"), 1),
            None,
        )
        .is_ok()
    );
    assert!(
        validate_reconnect_state(
            admitted(),
            identity(PlayerId(1), "MissionA", expected, Some("de-DE"), 1),
            None,
        )
        .is_ok()
    );
    assert!(validate_reconnect_state(admitted(), admitted(), None).is_ok());
}

#[test]
fn host_reconnect_directive_ends_the_complete_client_session() {
    let (incoming_tx, _incoming_rx) = std::sync::mpsc::channel();
    let error = handle(
        &incoming_tx,
        NetMsg::ReconnectRequired {
            reason: "late input predates rollback horizon".to_string(),
        },
    )
    .expect_err("directive must unwind the session into the reconnect loop");
    assert!(matches!(error, MultiplayerError::ReconnectRequired { .. }));
    assert!(error.to_string().contains("full-snapshot reconnect"));
    assert!(error.to_string().contains("rollback horizon"));
}

#[test]
fn reconnect_discards_commands_queued_for_abandoned_session() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    sender
        .send(NetOutbound::Input {
            origin_frame: 41,
            command: robin_engine::player_command::PlayerCommand::CrouchDown,
        })
        .expect("queue old-session command");
    sender
        .send(NetOutbound::ReadyToSim { frame: 40 })
        .expect("queue old-session readiness");

    assert_eq!(
        <NativeClientTransport<'_> as ClientTransport>::discard_outbound(&mut receiver),
        2
    );
    assert!(receiver.try_recv().is_err());
}

#[test]
fn client_transition_events_preserve_exact_prepare_bytes_and_commit_id() {
    let (incoming_tx, incoming_rx) = std::sync::mpsc::channel();
    let id = robin_engine::multiplayer::SnapshotTransitionId {
        session_id: robin_engine::multiplayer::MultiplayerSessionId([5; 32]),
        sequence: 9,
    };
    let save_bytes = vec![0, 17, 34, 255];
    handle(
        &incoming_tx,
        NetMsg::PrepareSnapshotTransition {
            id,
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 71,
                save_bytes: save_bytes.clone(),
            },
        },
    )
    .unwrap();
    assert!(matches!(
        incoming_rx.recv().unwrap(),
        NetEvent::PrepareSnapshotTransition {
            id: decoded_id,
            payload: robin_engine::multiplayer::SnapshotTransitionPayload::Save {
                mission_id: 71,
                save_bytes: decoded_bytes,
            },
        } if decoded_id == id && decoded_bytes == save_bytes
    ));

    handle(&incoming_tx, NetMsg::CommitSnapshotTransition { id }).unwrap();
    assert!(matches!(
        incoming_rx.recv().unwrap(),
        NetEvent::CommitSnapshotTransition { id: decoded_id }
            if decoded_id == id
    ));
}

fn issue_test_ticket(
    host_key: &iroh::SecretKey,
    session_id: [u8; 32],
    issued_at_epoch_s: u64,
) -> crate::multiplayer::join_ticket::BrowserJoinTicket {
    use crate::multiplayer::join_ticket::{
        BrowserContentEdition, BrowserJoinTicket, BrowserJoinTicketContent, InvitationLifetime,
    };
    let address = iroh::EndpointAddr::from(host_key.public())
        .with_relay_url("https://relay.example.invalid/".parse().unwrap());
    BrowserJoinTicket::issue(
        host_key,
        &address,
        session_id,
        issued_at_epoch_s,
        BrowserJoinTicketContent {
            content_edition: BrowserContentEdition::Demo,
            content_identity_sha256: "01".repeat(32),
            mission_id: "Dem_Lei_MP".to_owned(),
            mission_profile_id: Some(4),
            expected_players: 2,
        },
        InvitationLifetime::Timed,
    )
    .unwrap()
}

#[test]
fn ticket_auth_signs_seat_proof_binding_session_host_and_transport() {
    use robin_engine::multiplayer::{MultiplayerSessionId, browser_seat_proof_message};
    let host_key = iroh::SecretKey::from_bytes(&[7; 32]);
    let transport_key = iroh::SecretKey::from_bytes(&[3; 32]);
    let ticket = issue_test_ticket(&host_key, [9; 32], 2_000_000_000);
    let code = ticket.encode();

    let derived = super::ticket_auth_for(&ticket, &transport_key).expect("derive ticket auth");
    assert_eq!(derived.auth.join_code, code);
    assert_eq!(
        derived.auth.durable_public_key,
        *transport_key.public().as_bytes()
    );
    assert_eq!(
        derived.expected_session,
        MultiplayerSessionId([9; 32]),
        "Welcome pinning comes from the signed ticket session"
    );
    let public = iroh::PublicKey::from_bytes(&derived.auth.durable_public_key).unwrap();
    let signature =
        iroh::Signature::from_bytes(derived.auth.signature.as_slice().try_into().unwrap());
    let proof = browser_seat_proof_message(
        [9; 32],
        *host_key.public().as_bytes(),
        *transport_key.public().as_bytes(),
    );
    public
        .verify(&proof, &signature)
        .expect("seat proof verifies under the durable transport key");
    // The same signature must not authorize a different session binding.
    let wrong = browser_seat_proof_message(
        [8; 32],
        *host_key.public().as_bytes(),
        *transport_key.public().as_bytes(),
    );
    assert!(public.verify(&wrong, &signature).is_err());
}

#[test]
fn ticket_dial_address_refuses_a_different_host() {
    let host_key = iroh::SecretKey::from_bytes(&[7; 32]);
    let ticket = issue_test_ticket(&host_key, [9; 32], 2_000_000_000);
    let other_host = iroh::SecretKey::from_bytes(&[11; 32]).public();

    let error = super::dial_addr_for_ticket(&other_host.to_string(), &ticket).unwrap_err();
    assert!(error.to_string().contains("different host"), "{error}");
    // The ticket's own host (bare id or code-as-address) dials that host.
    let dialed =
        super::dial_addr_for_ticket(&host_key.public().to_string(), &ticket).expect("own host");
    assert_eq!(dialed.id, host_key.public());
    let dialed = super::dial_addr_for_ticket(&ticket.encode(), &ticket).expect("code as address");
    assert_eq!(dialed.id, host_key.public());
    assert!(dialed.addrs.iter().all(iroh::TransportAddr::is_relay));
}

#[test]
fn ticket_entry_rejects_invalid_and_expired_codes_before_dialing() {
    let host_key = iroh::SecretKey::from_bytes(&[7; 32]);
    let transport_key = iroh::SecretKey::from_bytes(&[3; 32]);
    let (in_tx, _in_rx) = std::sync::mpsc::channel();
    let (_out_tx, out_rx) = std::sync::mpsc::channel();

    let error = super::connect_client_with_key_and_ticket(
        transport_key.clone(),
        "some-host-endpoint",
        "rhmp3-not-a-ticket",
        "alice".into(),
        in_tx.clone(),
        out_rx,
    )
    .err()
    .expect("invalid code is refused");
    assert!(error.to_string().contains("browser join code"), "{error}");

    let now = crate::multiplayer::current_epoch_ms() / 1000;
    let expired = issue_test_ticket(&host_key, [9; 32], now - 3600).encode();
    let (_out_tx2, out_rx2) = std::sync::mpsc::channel();
    let error = super::connect_client_with_key_and_ticket(
        transport_key,
        "some-host-endpoint",
        expired,
        "alice".into(),
        in_tx,
        out_rx2,
    )
    .err()
    .expect("expired code is refused");
    assert!(error.to_string().contains("expired"), "{error}");
}

/// Fake-host ticket handshake over loopback (the `host_stream_close`
/// harness): the host verifies the presented seat proof the way
/// `authenticate_peer` does, then Welcomes `welcome_session`.
fn ticket_handshake(welcome_session: [u8; 32]) -> Result<(), String> {
    use crate::multiplayer::InboundFramePolicy;
    use crate::multiplayer::framing::{read_frame, write_frame};
    use crate::multiplayer::identity::GAME_ALPN;
    use robin_engine::multiplayer::browser_seat_proof_message;
    use std::time::Duration;

    let host_key = iroh::SecretKey::from_bytes(&[7; 32]);
    let session_id = [6; 32];
    let now = crate::multiplayer::current_epoch_ms() / 1000;
    let ticket = issue_test_ticket(&host_key, session_id, now);
    let code = ticket.encode();
    let (connect_tx, connect_rx) = std::sync::mpsc::channel::<String>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let host_code = code.clone();
    let host = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fake host runtime");
        runtime.block_on(async move {
            let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .secret_key(host_key)
                .alpns(vec![GAME_ALPN.to_vec()])
                .clear_ip_transports()
                .bind_addr("127.0.0.1:0")
                .expect("loopback bind address")
                .bind()
                .await
                .expect("bind fake host endpoint");
            let address = iroh::EndpointAddr::new(endpoint.id()).with_ip_addr(
                endpoint
                    .bound_sockets()
                    .into_iter()
                    .find(|socket| socket.is_ipv4())
                    .expect("bound IPv4 socket"),
            );
            connect_tx
                .send(serde_json::to_string(&address).unwrap())
                .expect("publish fake host address");
            let incoming = endpoint.accept().await.expect("client connection");
            let conn = incoming.await.expect("client QUIC handshake");
            let remote_id = conn.remote_id();
            let (mut send, mut recv) = conn.accept_bi().await.expect("client game stream");
            let hello = read_frame(&mut recv, InboundFramePolicy::ClientHello)
                .await
                .expect("read Hello");
            let Some(NetMsg::Hello {
                browser_auth: Some(auth),
                ..
            }) = hello
            else {
                panic!("ticket client must present BrowserPeerAuth in Hello: {hello:?}");
            };
            assert_eq!(auth.join_code, host_code);
            let public =
                iroh::PublicKey::from_bytes(&auth.durable_public_key).expect("durable key");
            let signature =
                iroh::Signature::from_bytes(auth.signature.as_slice().try_into().unwrap());
            let proof = browser_seat_proof_message(
                session_id,
                *endpoint.id().as_bytes(),
                *remote_id.as_bytes(),
            );
            public
                .verify(&proof, &signature)
                .expect("host verifies the native ticket seat proof");
            write_frame(
                &mut send,
                &NetMsg::Welcome {
                    your_seat: PlayerId(1),
                    mission_id: "Dem_Lei_MP".into(),
                    mission_seed: 7,
                    sim_config: robin_engine::engine::SimConfig::default(),
                    speech_timing_locale: None,
                    host_nickname: "host".into(),
                    session_id: robin_engine::multiplayer::MultiplayerSessionId(welcome_session),
                },
            )
            .await
            .expect("write Welcome");
            let _ = done_rx.await;
            drop((conn, send, recv));
            endpoint.close().await;
        });
    });
    let connect = connect_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("fake host address");

    let (client_in_tx, _client_in_rx) = std::sync::mpsc::channel();
    let (_client_out_tx, client_out_rx) = std::sync::mpsc::channel();
    let result = super::connect_client_with_key_and_ticket(
        iroh::SecretKey::from_bytes(&[3; 32]),
        connect,
        code,
        "alice".into(),
        client_in_tx,
        client_out_rx,
    );
    let outcome = match result {
        Ok(mut client) => {
            let session = client.session_metadata().expect("client received Welcome");
            assert_eq!(
                session.session_id,
                robin_engine::multiplayer::MultiplayerSessionId(welcome_session)
            );
            client.shutdown();
            Ok(())
        }
        Err(error) => {
            let _ = done_tx.send(());
            host.join().expect("fake host task");
            return Err(error.to_string());
        }
    };
    let _ = done_tx.send(());
    host.join().expect("fake host task");
    outcome
}

#[test]
fn ticket_client_presents_auth_and_accepts_the_ticket_session() {
    ticket_handshake([6; 32]).expect("matching-session Welcome is admitted");
}

#[test]
fn ticket_client_rejects_a_welcome_from_another_session() {
    // The shared initial-handshake loop retries a mismatched Welcome until
    // its connect budget expires, so the surfaced error is the exhausted
    // handshake rather than the mismatch text; the pin is that no session
    // is admitted (contrast the matching-session test).
    let error = ticket_handshake([7; 32]).unwrap_err();
    assert!(error.contains("initial handshake"), "{error}");
}
