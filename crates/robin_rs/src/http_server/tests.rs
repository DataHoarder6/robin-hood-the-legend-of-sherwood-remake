//! Transport, lifecycle and shared-dispatch tests for the script-RPC server.

use super::*;
#[cfg(all(feature = "script-rpc", not(target_arch = "wasm32")))]
use super::{dispatch::dispatch_query, transport::start};
#[cfg(all(feature = "script-rpc", not(target_arch = "wasm32")))]
use std::{collections::BTreeSet, time::Duration};

#[cfg(all(test, not(feature = "script-rpc"), not(target_arch = "wasm32")))]
mod disabled_transport_tests {
    use super::*;

    #[test]
    fn native_listener_requires_feature_but_disabled_ingress_remains_usable() {
        let replay = Arc::new(crate::replay_service::ReplayService::default());
        let mut transport = HttpTransport::default();
        assert!(
            transport
                .start(DEFAULT_PORT, replay.exports(), replay.launches())
                .is_err()
        );
        assert!(!transport.is_started());
        transport
            .start(0, replay.exports(), replay.launches())
            .unwrap();
        let _ingress = transport.attach();
        transport.stop();
        assert!(!transport.is_started());
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod browser_transport_tests {
    use super::*;

    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn stop_rejects_an_already_deferred_browser_promise_without_another_tick() {
        use futures::FutureExt as _;
        let replay = Arc::new(crate::replay_service::ReplayService::default());
        let mut transport = HttpTransport::default();
        transport
            .start(0, replay.exports(), replay.launches())
            .unwrap();
        let mut ingress = transport.attach();
        // Match the browser's plain JS object, not serde-wasm-bindgen's
        // default Map representation of serde_json::Value objects.
        let value =
            js_sys::JSON::parse(r#"{"method":"set-paused","params":{"paused":true}}"#).unwrap();
        let mut promise = Box::pin(wasm_rpc::rh_rpc(value));
        if let Some(reply) = promise.as_mut().now_or_never() {
            // wasm panic aborts without running Drop. Release the bridge before
            // reporting a bad fixture so one failure cannot contaminate tests.
            transport.stop();
            panic!("deferred RPC completed before mission dispatch: {reply:?}");
        }
        let request = ingress.take_requests().pop().expect("queued request");
        ingress.defer_request(
            DeferredRequest::Step(StepKind::SetPaused { paused: true }),
            request.response_tx,
            true,
        );
        transport.stop();
        assert_eq!(
            promise.await.unwrap_err().as_string().as_deref(),
            Some("HTTP transport stopped")
        );
        assert!(ingress.take_pending_steps().is_empty());
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn early_requests_survive_owner_transfer_and_stop_allows_rebinding() {
        let replay = Arc::new(crate::replay_service::ReplayService::default());
        let mut early = HttpTransport::default();
        early.start(0, replay.exports(), replay.launches()).unwrap();
        let queue = BROWSER_QUEUE
            .with(|binding| binding.borrow().upgrade())
            .unwrap();
        let (response_tx, _rx) = Responder::channel();
        queue.lock().unwrap().push_back(HttpRequest {
            payload: HttpPayload::LoadReplay {
                data: b"early replay".to_vec(),
                paused: true,
            },
            response_tx,
        });
        let mut application = early;
        // Native port options are irrelevant to the browser bridge binding.
        application
            .start(DEFAULT_PORT, replay.exports(), replay.launches())
            .unwrap();
        let mut mission = application.attach();
        assert_eq!(mission.take_requests().len(), 1);
        let mut replacement = HttpTransport::default();
        assert!(
            replacement
                .start(0, replay.exports(), replay.launches())
                .is_err()
        );
        application.stop();
        // The old mission and a caller still retain the old queue, but neither
        // can prevent a new application from taking over the JS entry point.
        replacement
            .start(0, replay.exports(), replay.launches())
            .unwrap();
        let current = BROWSER_QUEUE
            .with(|binding| binding.borrow().upgrade())
            .unwrap();
        assert!(!Arc::ptr_eq(&queue, &current));
    }
}

#[cfg(all(test, feature = "script-rpc", not(target_arch = "wasm32")))]
mod transport_lifecycle_tests {
    use super::*;
    use std::io::Write;

    fn running() -> (HttpTransport, Arc<crate::replay_service::ReplayService>) {
        let replay = Arc::new(crate::replay_service::ReplayService::default());
        let server =
            start(0, replay.exports(), replay.launches()).expect("ephemeral HTTP listener");
        let port = server.bind_addr.port();
        (
            HttpTransport {
                port: Some(port),
                server: Some(server),
            },
            replay,
        )
    }

    #[test]
    fn occupied_port_uses_next_available_port() {
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = occupied.local_addr().unwrap().port();
        let replay = Arc::new(crate::replay_service::ReplayService::default());
        let server = start(port, replay.exports(), replay.launches()).unwrap();
        assert!(server.bind_addr.port() > port);
        assert!(std::net::TcpStream::connect(server.bind_addr).is_ok());
        // The original listener is still alive; retrying did not share its port.
        assert_eq!(occupied.local_addr().unwrap().port(), port);
    }

    #[test]
    fn socket_disconnect_cancels_queued_and_deferred_requests() {
        for deferred in [false, true] {
            let (mut transport, _) = running();
            let port = transport.port.unwrap();
            let mut ingress = transport.attach();
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let body = r#"{"paused":true}"#;
            write!(client, "POST /set-paused HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let request = loop {
                if let Some(request) = ingress.take_requests().pop() {
                    break request;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "socket request was not queued"
                );
                thread::yield_now();
            };
            let cancelled = request.response_tx.cancellation_observer();
            let queued = if deferred {
                ingress.defer_request(
                    DeferredRequest::Step(StepKind::SetPaused { paused: true }),
                    request.response_tx,
                    true,
                );
                None
            } else {
                Some(request)
            };
            client.shutdown(std::net::Shutdown::Both).unwrap();
            drop(client);
            // Observe transport cancellation itself, without driving a mission
            // tick or asking admission to notice a disconnected fixture.
            while !cancelled() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "Hyper retained the disconnected caller's reply future"
                );
                thread::yield_now();
            }
            if let Some(request) = queued {
                assert!(!request.response_tx.admit());
            }
            assert!(ingress.take_pending_steps().is_empty());
            transport.stop();
        }
    }

    #[test]
    fn stop_prevents_admission_after_inbox_extraction() {
        let (mut transport, _) = running();
        let queue = transport.server.as_ref().unwrap().queue.clone();
        let mut ingress = transport.attach();
        let (response_tx, _reply) = Responder::channel();
        queue.lock().unwrap().push_back(HttpRequest {
            payload: HttpPayload::Console("cheat".into()),
            response_tx: response_tx.with_router(&queue),
        });
        let request = ingress.take_requests().pop().unwrap();
        transport.stop();
        assert!(!request.admit_unless_deferred());
    }

    #[test]
    fn repeated_binding_checks_port_and_replay_authority_and_stop_releases_port() {
        let (mut transport, replay) = running();
        let port = transport.port.unwrap();
        transport
            .start(port, replay.exports(), replay.launches())
            .unwrap();
        assert!(
            transport
                .start(0, replay.exports(), replay.launches())
                .is_err()
        );
        let other = Arc::new(crate::replay_service::ReplayService::default());
        assert!(
            transport
                .start(port, other.exports(), replay.launches())
                .is_err()
        );
        assert!(
            transport
                .start(port, replay.exports(), other.launches())
                .is_err()
        );
        transport.stop();
        assert!(!transport.is_started());
        transport
            .start(port, other.exports(), other.launches())
            .expect("rebind with new authority");
        assert!(transport.matches_replay(&other.exports(), &other.launches()));
    }

    #[test]
    fn stop_cancels_a_reply_already_deferred_by_the_mission() {
        let (mut transport, _) = running();
        let queue = transport.server.as_ref().unwrap().queue.clone();
        let mut ingress = transport.attach();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(relay(&queue, HttpPayload::SetPaused { paused: true }))
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(request) = ingress.take_requests().pop() {
                // Keep the responder alive in the mission's deferred queue.
                ingress.defer_request(
                    DeferredRequest::Step(StepKind::SetPaused { paused: true }),
                    request.response_tx,
                    true,
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "request did not reach ingress"
            );
            thread::yield_now();
        }
        transport.stop();
        assert_eq!(worker.join().unwrap().0, 400);
    }

    #[test]
    fn repeated_start_reports_a_listener_that_has_exited() {
        let (mut transport, replay) = running();
        let port = transport.port.unwrap();
        transport
            .server
            .as_mut()
            .unwrap()
            .stop
            .take()
            .unwrap()
            .send(())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !transport
            .server
            .as_ref()
            .unwrap()
            .listener
            .as_ref()
            .unwrap()
            .is_finished()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "listener did not exit"
            );
            thread::yield_now();
        }
        assert!(
            transport
                .start(port, replay.exports(), replay.launches())
                .unwrap_err()
                .contains("exited")
        );
        transport.stop();
        transport
            .start(port, replay.exports(), replay.launches())
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stop_rebinds_after_a_completed_http_connection() {
        use std::io::Read;
        let (mut transport, replay) = running();
        let port = transport.port.unwrap();
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            client,
            "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        transport.stop();
        transport
            .start(port, replay.exports(), replay.launches())
            .expect("rebind despite TIME_WAIT");
    }

    #[test]
    fn shutdown_does_not_wait_forever_for_an_incomplete_request_body() {
        let (mut transport, replay) = running();
        let port = transport.port.unwrap();
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(client, "POST /console HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 100\r\nContent-Type: application/json\r\n\r\n{{").unwrap();
        // Allow the connection task to begin acquiring the incomplete body.
        thread::sleep(Duration::from_millis(50));
        let before = std::time::Instant::now();
        transport.stop();
        assert!(before.elapsed() < Duration::from_secs(2));
        transport
            .start(port, replay.exports(), replay.launches())
            .expect("listener released after partial body");
    }

    #[test]
    fn shutdown_cancels_a_continuously_trickled_body() {
        let (mut transport, _) = running();
        let port = transport.port.unwrap();
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        write!(
            client,
            "POST /console HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 1000000\r\n\r\n{{"
        )
        .unwrap();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_finished = finished.clone();
        let writer = thread::spawn(move || {
            while !writer_finished.load(std::sync::atomic::Ordering::Acquire) {
                if client.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        thread::sleep(Duration::from_millis(50));
        let before = std::time::Instant::now();
        transport.stop();
        let elapsed = before.elapsed();
        finished.store(true, std::sync::atomic::Ordering::Release);
        writer.join().unwrap();
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn native_transport_preserves_security_and_early_replay_header_rejection() {
        use std::io::Read;
        let (transport, _) = running();
        let port = transport.port.unwrap();
        let exchange = |request: String| {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            client.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        };
        assert!(
            exchange(format!(
                "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ))
            .starts_with("HTTP/1.1 200")
        );
        assert!(exchange(format!("GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://example.com\r\nConnection: close\r\n\r\n")).starts_with("HTTP/1.1 403"));
        assert!(
            exchange(
                "GET /info HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n".into()
            )
            .starts_with("HTTP/1.1 403")
        );
        // No chunk/body follows: validation must reject from headers alone.
        let response = exchange(format!(
            "POST /load-replay HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
        ));
        assert!(response.starts_with("HTTP/1.1 400"));
        assert!(response.contains("Transfer-Encoding"));
    }

    #[test]
    fn native_query_validation_happens_before_mission_admission() {
        use std::io::Read;
        let (transport, _) = running();
        let port = transport.port.unwrap();
        let mut ingress = transport.attach();
        for path in [
            "/screenshot?frame=bad",
            "/screenshot?view_cones=maybe",
            "/screenshot?frame=1&frame=2",
            "/script/decompile?class=%FF",
        ] {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write!(
                client,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
            assert!(response.contains("\"error\""));
            assert!(
                ingress.take_requests().is_empty(),
                "invalid query reached the mission"
            );
        }
        for path in [
            "/screenshot?view_cones&frame=12",
            "/script/decompile?class=Guard%20A%2BB",
        ] {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write!(
                client,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let request = loop {
                if let Some(request) = ingress.take_requests().pop() {
                    break request;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "valid query was not queued"
                );
                thread::yield_now();
            };
            match &request.payload {
                HttpPayload::Screenshot(value) => {
                    assert_eq!(value.frame, Some(12));
                    assert_eq!(value.flags.view_cones, Some(true));
                }
                HttpPayload::Decompile { class } => assert_eq!(class.as_deref(), Some("Guard A+B")),
                _ => panic!("unexpected query payload"),
            }
            assert!(request.response_tx.admit());
            request
                .response_tx
                .send(Ok(serde_json::json!({"ok": true}).into()));
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        }
    }
}

#[cfg(all(test, feature = "script-rpc", not(target_arch = "wasm32")))]
mod dispatch_tests {
    use super::*;

    /// A single-player mission reports no multiplayer block; the facts still
    /// have to name a phase because `/state` requires them beside a transport.
    fn detached_session_facts() -> SessionFacts {
        SessionFacts {
            admission: crate::game_session::MultiplayerAdmission::NotRequired,
            begin_sim_frame: None,
            last_compared_hash_frame: None,
            desync_count: 0,
            final_operation: robin_engine::game_operation::GameCode::LevelInProgress,
        }
    }

    #[test]
    fn shared_dispatch_preserves_admission_commands_queries_and_capability_differences() {
        for graphical in [false, true] {
            let (mut engine, assets) =
                robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
            let mut host = crate::host::Host::scratch(1024.0, 768.0);
            let mut ingress = SessionIngress::detached_for_test();
            // Cancellation must occur before taint accounting or mutation.
            drop(ingress.enqueue_for_test(HttpPayload::Console("UNBLIP".into())));
            let command = ingress.enqueue_for_test(HttpPayload::Command(PlayerCommand::CrouchDown));
            let debug = ingress.enqueue_for_test(HttpPayload::HostDebug);
            let screenshot =
                ingress.enqueue_for_test(HttpPayload::Screenshot(ScreenshotRequest::default()));
            let step = ingress.enqueue_for_test(HttpPayload::StepForward {
                request: StepRequest::default(),
            });
            let process = ingress.enqueue_for_test(HttpPayload::GetReplay);
            let mut selected = None;
            let commands = if graphical {
                let mut commands = FrameCommands::new();
                let external = ingress.drain(
                    &mut engine,
                    &mut host.frontend,
                    &host.transport,
                    &assets,
                    &mut commands,
                    detached_session_facts(),
                    None,
                );
                assert!(external.is_empty());
                commands
            } else {
                ingress.drain_headless(&mut engine, &assets, &mut selected)
            };
            assert_eq!(commands.commands.len(), 1);
            assert_eq!(
                commands.commands[0].player_id,
                robin_engine::player_command::PlayerId::HOST
            );
            assert!(matches!(
                commands.commands[0].command,
                PlayerCommand::CrouchDown
            ));
            assert!(
                matches!(command.try_recv().unwrap(), Ok(ReplyBody::Json(value)) if value == serde_json::json!({"ok": true}))
            );
            let debug_reply = debug.try_recv().unwrap();
            if graphical {
                assert!(matches!(debug_reply, Ok(ReplyBody::Json(_))));
                assert!(
                    screenshot.try_recv().is_err(),
                    "graphical capture remains deferred"
                );
                assert_eq!(
                    ingress
                        .take_pending_screenshots(engine.frame_counter())
                        .len(),
                    1
                );
            } else {
                assert!(
                    matches!(debug_reply, Err(error) if error.kind == RpcErrorKind::UnavailableCapability && error.message == "host-debug is unavailable in a headless runner")
                );
                assert!(
                    matches!(screenshot.try_recv().unwrap(), Err(error) if error.kind == RpcErrorKind::UnavailableCapability)
                );
            }
            assert!(step.try_recv().is_err());
            assert_eq!(ingress.take_pending_steps().len(), 1);
            assert!(
                matches!(process.try_recv().unwrap(), Err(error) if error.kind == RpcErrorKind::UnavailableCapability)
            );
            assert_eq!(
                ingress.take_pending_replay_taints(),
                BTreeSet::from([
                    InputTaintKind::HttpPlayerCommand,
                    InputTaintKind::HttpSimulationStep,
                ])
            );
        }
    }

    /// Drive one `POST /command` campaign selection through the real ingress
    /// drain and return only the events it produced.
    fn commit_campaign_choice_over_http(
        engine: &mut Engine,
        assets: &LevelAssets,
        host: &mut crate::host::Host,
        seat: robin_engine::player_command::PlayerId,
        mission_idx: Option<usize>,
    ) -> crate::observability::EventsPage {
        let (net, _incoming, _outgoing, _, _) = crate::multiplayer::NetChannels::new();
        host.transport = crate::host::HostTransport::test_session(net, seat);
        let mut ingress = SessionIngress::detached_for_test();
        let since =
            crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        let reply = ingress.enqueue_for_test(HttpPayload::Command(
            PlayerCommand::CampaignSelectNextMission { mission_idx },
        ));
        let mut commands = FrameCommands::new();
        ingress.drain(
            engine,
            &mut host.frontend,
            &host.transport,
            assets,
            &mut commands,
            detached_session_facts(),
            None,
        );
        assert!(
            matches!(reply.try_recv().unwrap(), Ok(ReplyBody::Json(value)) if value == serde_json::json!({"ok": true})),
            "the HTTP command is admitted"
        );
        crate::observability::events_page(Some(since), crate::observability::MAX_PAGE)
    }

    /// The campaign proof's driver commits through `POST /command`, not the
    /// mouse: that commit must record the same durable event once, with the
    /// mission index and committing seat. A no-op index and a peer's command
    /// are not commits and record nothing.
    #[test]
    fn http_command_campaign_choice_event_records_mission_and_seat() {
        let _events = crate::observability::isolate_session_events();
        let (mut engine, assets) = robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
        let mut host = crate::host::Host::scratch(1024.0, 768.0);

        let page = commit_campaign_choice_over_http(
            &mut engine,
            &assets,
            &mut host,
            robin_engine::player_command::PlayerId::HOST,
            Some(4),
        );
        let choices: Vec<&serde_json::Value> = page
            .events
            .iter()
            .filter(|event| event["kind"] == "campaign_choice")
            .collect();
        assert_eq!(
            choices.len(),
            1,
            "one HTTP commit records exactly one event: {page:?}"
        );
        assert_eq!(choices[0]["seat"], 0, "{page:?}");
        assert_eq!(choices[0]["detail"]["mission_idx"], 4, "{page:?}");

        let page = commit_campaign_choice_over_http(
            &mut engine,
            &assets,
            &mut host,
            robin_engine::player_command::PlayerId::HOST,
            None,
        );
        assert!(
            page.events
                .iter()
                .all(|event| event["kind"] != "campaign_choice"),
            "a no-op proposal records no event: {page:?}"
        );

        let page = commit_campaign_choice_over_http(
            &mut engine,
            &assets,
            &mut host,
            robin_engine::player_command::PlayerId(1),
            Some(4),
        );
        assert!(
            page.events
                .iter()
                .all(|event| event["kind"] != "campaign_choice"),
            "a peer's command records no event: {page:?}"
        );
    }

    /// The developer trigger ends the mission through the flag the mission
    /// phase reads, so the code — and everything the session stages from it —
    /// is the mission's own, not the request's. The decision is a command:
    /// every seat applies it, which is what makes a mission end a session fact.
    #[test]
    fn a_mission_result_queues_the_mission_end_command_its_tick_reads() {
        use robin_engine::game_operation::{GameCode, MissionResult};
        use robin_engine::player_command::{PlayerCommand, PlayerId};
        for (result, name, code) in [
            // WIN raises the 235 prompt; the mission ends only when accepted.
            (MissionResult::Won, "won", GameCode::LevelInProgress),
            (MissionResult::Lost, "lost", GameCode::LevelFailed),
            (
                MissionResult::Aborted,
                "aborted",
                GameCode::LevelInterrupted,
            ),
        ] {
            let (mut engine, assets) =
                robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
            let mut ingress = SessionIngress::detached_for_test();
            let reply = ingress.enqueue_for_test(HttpPayload::MissionResult(result));
            let mut selected = None;
            let queued = ingress.drain_headless(&mut engine, &assets, &mut selected);
            let Ok(ReplyBody::Json(document)) = reply.try_recv().unwrap() else {
                panic!("{name}: the request answers with its admission document");
            };
            assert_eq!(document["result"], name);
            assert_eq!(
                document["operation"],
                code.wire_name(),
                "{name}: the reply names the code the tick will return"
            );
            assert_eq!(
                queued.commands.len(),
                1,
                "{name}: the trigger is one command, not a host-local mutation"
            );
            assert_eq!(queued.commands[0].player_id, PlayerId::HOST);
            assert!(
                matches!(
                    queued.commands[0].command,
                    PlayerCommand::ForceMissionEnd { result: queued } if queued == result
                ),
                "{name}: the queued command carries the decision"
            );
            // The command latches the flag and the same frame's mission phase
            // reads it: the code the reply named is the code this frame returns.
            // WIN is the exception — it raises the prompt and keeps running.
            let tick = engine
                .advance_frame(
                    &assets,
                    engine_api::SimulationFrameInput::new(
                        queued.commands.into_iter().map(Into::into).collect(),
                    ),
                )
                .expect("apply the mission-end command");
            assert_eq!(tick.game_code(), code, "{name}: the tick returns the code");
        }
    }

    /// A console mission-end cheat is the same decision as `/mission-result`:
    /// it must be a replicated command every seat applies in one frame, not a
    /// local engine mutation that leaves the host ahead of its peers. Applying
    /// it locally is what made a joining seat finalize achievements inside a
    /// rollback and panic at `achievement effect after finalization`.
    #[test]
    fn a_console_mission_end_queues_the_authoritative_command_instead_of_a_local_cheat() {
        use robin_engine::game_operation::{GameCode, MissionResult};
        use robin_engine::player_command::{PlayerCommand, PlayerId};
        for (command, result, code) in [
            // WIN is a normal win now: it marks the win and raises the 235
            // leave prompt, so the mission keeps running until the player
            // accepts. The finish badge stays if the prompt is declined.
            ("WIN", MissionResult::Won, GameCode::LevelInProgress),
            ("LOOSE", MissionResult::Lost, GameCode::LevelFailed),
        ] {
            let (mut engine, assets) =
                robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
            let mut ingress = SessionIngress::detached_for_test();
            let reply = ingress.enqueue_for_test(HttpPayload::Console(command.into()));
            let mut selected = None;
            let queued = ingress.drain_headless(&mut engine, &assets, &mut selected);
            let Ok(ReplyBody::Json(document)) = reply.try_recv().unwrap() else {
                panic!("{command}: the request answers with its admission document");
            };
            assert_eq!(
                document["operation"],
                code.wire_name(),
                "{command}: the reply names the code the tick will return"
            );
            assert_eq!(
                queued.commands.len(),
                1,
                "{command}: a mission end is one authoritative command, not a local cheat"
            );
            assert_eq!(queued.commands[0].player_id, PlayerId::HOST);
            assert!(
                matches!(
                    queued.commands[0].command,
                    PlayerCommand::ForceMissionEnd { result: queued } if queued == result
                ),
                "{command}: the queued command carries the decision"
            );
            let tick = engine
                .advance_frame(
                    &assets,
                    engine_api::SimulationFrameInput::new(
                        queued.commands.into_iter().map(Into::into).collect(),
                    ),
                )
                .expect("apply the mission-end command");
            assert_eq!(
                tick.game_code(),
                code,
                "{command}: the tick returns the code"
            );
            if result == MissionResult::Won {
                assert!(
                    engine.mission().mission_won,
                    "WIN records the win so the rail's finish badge survives a decline"
                );
                assert!(
                    !engine.mission().quit_won,
                    "WIN leaves the mission running for the 235 prompt"
                );
                let rail = crate::sherwood_hud::SherwoodButtonEnable::in_mission(
                    engine.mission().mission_won,
                );
                assert!(rail.start_mission, "the finish badge is enabled after WIN");
            }
        }
    }

    /// No mission is a refusal with a reason, never a silent no-op that leaves
    /// a driver believing it ended something.
    #[test]
    fn a_mission_result_is_refused_while_no_mission_session_exists() {
        let router: Queue = Arc::new(Mutex::new(RequestRouter::default()));
        let (response_tx, reply) = Responder::channel();
        router.lock().unwrap().push_back(HttpRequest {
            payload: HttpPayload::MissionResult(robin_engine::game_operation::MissionResult::Lost),
            response_tx,
        });
        assert!(
            matches!(
                reply.try_recv().unwrap(),
                Err(error) if error.kind == RpcErrorKind::UnavailableCapability
                    && error.message.contains("engine not ready")
            ),
            "a mission-end request with no mission is an explicit error"
        );
    }

    #[test]
    fn headless_diagnostic_policy_omits_rng_without_mutating_live_engine() {
        for graphical in [false, true] {
            let (mut engine, mut assets) =
                robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
            engine = Engine::new(engine_api::EngineArgs {
                campaign: engine.campaign().clone(),
                level: engine_api::LevelLoadArgs {
                    assets: &mut assets,
                    level_directory: "",
                    progress: &mut |_| {},
                    loaded: robin_engine::level_data::LoadedLevel::empty(),
                    bg_pixel_dims: (0.0, 0.0),
                },
                ground_mark_sprite: None,
                titbit_row_frame_counts: Vec::new(),
                rng_seed: 0,
                original_rng_replay: Some(vec![11, 22]),
                sim_config: engine_api::SimConfig {
                    script_enabled: false,
                    ..Default::default()
                },
            })
            .expect("original RNG diagnostic fixture");
            let rng_cursor = engine.original_rng_replay_cursor();
            assert!(rng_cursor.is_some());
            let mut ingress = SessionIngress::detached_for_test();
            let dump = ingress.enqueue_for_test(HttpPayload::EngineDump);
            if graphical {
                let mut host = crate::host::Host::scratch(1024.0, 768.0);
                ingress.drain(
                    &mut engine,
                    &mut host.frontend,
                    &host.transport,
                    &assets,
                    &mut FrameCommands::new(),
                    detached_session_facts(),
                    None,
                );
                assert!(
                    matches!(dump.try_recv().unwrap(), Err(error) if error.kind == RpcErrorKind::Internal && error.message.starts_with("engine serialize:"))
                );
            } else {
                ingress.drain_headless(&mut engine, &assets, &mut None);
                assert!(matches!(dump.try_recv().unwrap(), Ok(ReplyBody::Json(_))));
            }
            assert_eq!(engine.original_rng_replay_cursor(), rng_cursor);
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), test)]
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    fn query_dispatch_has_only_read_authority() {
        // Function-pointer coercion is a compile-time capability proof: adding
        // mutable state, frontend input, or command sinks breaks this contract.
        let _: fn(QueryRequest, &Engine, &LevelAssets) -> Reply = dispatch_query;
        let _: fn(
            &Engine,
            &crate::host::HostFrontend,
            robin_engine::player_command::PlayerId,
            &LevelAssets,
            Option<crate::sherwood_hud::SherwoodHudDebug>,
        ) -> serde_json::Value = snapshot_host_debug;
    }

    #[cfg_attr(not(target_arch = "wasm32"), test)]
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    fn transport_classification_separates_authority_without_losing_arguments() {
        for payload in [
            HttpPayload::EngineDump,
            HttpPayload::LevelAssets,
            HttpPayload::Script,
        ] {
            assert!(matches!(payload.classify(), RoutedRequest::Query(_)));
        }
        assert!(matches!(
            HttpPayload::HostDebug.classify(),
            RoutedRequest::HostDebug
        ));
        assert!(
            matches!(HttpPayload::Decompile { class: Some("Mission".into()) }.classify(), RoutedRequest::Query(QueryRequest::Decompile { class: Some(class) }) if class == "Mission")
        );
        assert!(
            matches!(HttpPayload::Native { name: "test".into(), args: vec![1, -2], this: Some(3) }.classify(), RoutedRequest::Command(CommandRequest::Native { name, args, this: Some(3) }) if name == "test" && args == [1, -2])
        );
        assert!(
            matches!(HttpPayload::Console("UNBLIP".into()).classify(), RoutedRequest::Command(CommandRequest::Console(command)) if command == "UNBLIP")
        );
        assert!(matches!(
            HttpPayload::Command(PlayerCommand::CrouchDown).classify(),
            RoutedRequest::Command(CommandRequest::Player(PlayerCommand::CrouchDown))
        ));
        assert!(
            matches!(HttpPayload::Batch(vec![]).classify(), RoutedRequest::Command(CommandRequest::Batch(calls)) if calls.is_empty())
        );
        assert!(matches!(
            HttpPayload::GetReplay.classify(),
            RoutedRequest::Process(ProcessRequest::ExportReplay)
        ));
        assert!(
            matches!(HttpPayload::LoadReplay { data: b"encoded".to_vec(), paused: true }.classify(), RoutedRequest::Process(ProcessRequest::LoadReplay { data, paused: true }) if data == b"encoded")
        );
    }

    #[test]
    fn step_request_defaults_to_one_tick_and_auto_dismiss() {
        let request: StepRequest = serde_json::from_value(serde_json::json!({}))
            .expect("empty step request uses documented defaults");
        assert_eq!(request, StepRequest::default());
        assert_eq!(request.n, 1);
        assert!(request.modal_policy.auto_dismiss);
        assert!(!request.modal_policy.synchronized_multiplayer);
    }

    #[test]
    fn step_request_requires_explicit_multiplayer_synchronization() {
        let request: StepRequest = serde_json::from_value(serde_json::json!({
            "n": 2,
            "synchronized_multiplayer": true,
        }))
        .expect("explicit multiplayer step policy");
        assert!(request.modal_policy.synchronized_multiplayer);
    }

    #[test]
    fn step_request_decodes_typed_modal_outcomes() {
        let dismissal = HttpModalDismissal {
            kind: ModalKind::Dialog { dialog_id: 17 },
            result: DialogResult::Aborted,
        };
        let request: StepRequest = serde_json::from_value(serde_json::json!({
            "n": 4,
            "auto_dismiss": false,
            "dismissals": [serde_json::to_value(&dismissal).expect("dismissal JSON")],
        }))
        .expect("typed step request");
        assert_eq!(request.n, 4);
        assert!(!request.modal_policy.auto_dismiss);
        assert_eq!(request.modal_policy.dismissals, vec![dismissal]);
    }

    #[test]
    fn ranked_input_taints_cover_every_mutating_automation_lane() {
        let cases = vec![
            (
                HttpPayload::Command(PlayerCommand::CrouchDown),
                InputTaintKind::HttpPlayerCommand,
            ),
            (
                HttpPayload::StepForward {
                    request: StepRequest::default(),
                },
                InputTaintKind::HttpSimulationStep,
            ),
            (
                HttpPayload::StepBack {
                    request: StepRequest::default(),
                },
                InputTaintKind::HttpSimulationStep,
            ),
            (
                HttpPayload::GoToFrame {
                    target: 20,
                    checkpoint_only: false,
                    modal_policy: StepModalPolicy::default(),
                },
                InputTaintKind::HttpSimulationStep,
            ),
            (
                HttpPayload::SetPaused { paused: true },
                InputTaintKind::HttpSimulationStep,
            ),
            (
                HttpPayload::Native {
                    name: "SetMoney".into(),
                    args: vec![100],
                    this: None,
                },
                InputTaintKind::HttpStateMutation,
            ),
            (
                HttpPayload::Batch(vec![NativeCall {
                    op: "SetMoney".into(),
                    args: vec![100],
                    this: None,
                }]),
                InputTaintKind::HttpStateMutation,
            ),
            (
                HttpPayload::MissionResult(robin_engine::game_operation::MissionResult::Lost),
                InputTaintKind::HttpStateMutation,
            ),
            (
                HttpPayload::Console("UNBLIP".into()),
                InputTaintKind::ConsoleCommand,
            ),
            (
                HttpPayload::LoadReplay {
                    data: b"binary-fixture".to_vec(),
                    paused: false,
                },
                InputTaintKind::ReplayPlayback,
            ),
        ];
        let mut ingress = SessionIngress::detached_for_test();
        for (payload, expected) in &cases {
            assert_eq!(ranked_input_taint(payload), Some(*expected));
            ingress.observe_ranked_input_taint(payload);
        }
        assert_eq!(
            ingress.take_pending_replay_taints(),
            BTreeSet::from([
                InputTaintKind::HttpPlayerCommand,
                InputTaintKind::HttpSimulationStep,
                InputTaintKind::HttpStateMutation,
                InputTaintKind::ConsoleCommand,
                InputTaintKind::ReplayPlayback,
            ]),
            "the exact ingress hook must retain every observed mutating lane"
        );
        assert_eq!(ranked_input_taint(&HttpPayload::GetReplay), None);
    }

    #[test]
    fn browser_guard_rejects_any_origin_header() {
        assert!(
            browser_rejection_reason(
                Some("https://evil.example"),
                None,
                Some("127.0.0.1:17640"),
                17640
            )
            .is_some()
        );
        // Even a "local-looking" Origin is rejected: no browser client exists.
        assert!(
            browser_rejection_reason(
                Some("http://127.0.0.1:17640"),
                None,
                Some("127.0.0.1:17640"),
                17640
            )
            .is_some()
        );
    }

    #[test]
    fn browser_guard_rejects_cross_site_fetch_metadata() {
        assert!(
            browser_rejection_reason(None, Some("cross-site"), Some("127.0.0.1:17640"), 17640)
                .is_some()
        );
        assert!(
            browser_rejection_reason(None, Some("same-site"), Some("127.0.0.1:17640"), 17640)
                .is_some()
        );
        assert!(
            browser_rejection_reason(None, Some("none"), Some("127.0.0.1:17640"), 17640).is_none()
        );
        assert!(
            browser_rejection_reason(None, Some("same-origin"), Some("127.0.0.1:17640"), 17640)
                .is_none()
        );
    }

    #[test]
    fn browser_guard_rejects_foreign_or_missing_host() {
        assert!(
            browser_rejection_reason(None, None, Some("attacker.example:17640"), 17640).is_some()
        );
        assert!(browser_rejection_reason(None, None, Some("127.0.0.1:9999"), 17640).is_some());
        assert!(browser_rejection_reason(None, None, None, 17640).is_some());
        // The curl default workflow keeps working.
        assert!(browser_rejection_reason(None, None, Some("127.0.0.1:17640"), 17640).is_none());
        assert!(browser_rejection_reason(None, None, Some("localhost:17640"), 17640).is_none());
        assert!(browser_rejection_reason(None, None, Some("LOCALHOST:17640"), 17640).is_none());
    }

    #[cfg(all(feature = "script-rpc", not(target_arch = "wasm32")))]
    #[test]
    fn screenshot_query_parses_frame_and_full_map() {
        let req =
            crate::http_server::query::screenshot("frame=10&full_map=1&hide_ui=true&entity_ids=0")
                .unwrap();
        assert_eq!(req.frame, Some(10));
        assert!(req.full_map);
        assert!(req.hide_ui);
        assert_eq!(req.flags.entity_ids, Some(false));
    }

    /// A driver clicks the StartMission control instead of guessing panel
    /// geometry: `/host-debug` must publish the exact rect the HUD hit-tests,
    /// plus the confirmation that owns input once the click opens it.
    #[test]
    fn host_debug_publishes_the_sherwood_start_mission_rect_and_confirmation() {
        let (engine, assets) = robin_engine::test_support::fresh_engine_sized(1024.0, 768.0);
        let host = crate::host::Host::scratch(1024.0, 768.0);
        let layout = crate::sherwood_hud::SherwoodHudLayout::for_resolution(
            1024,
            768,
            &crate::sherwood_hud::SherwoodButtonSprites::default(),
        );
        let debug = snapshot_host_debug(
            &engine,
            &host.frontend,
            robin_engine::player_command::PlayerId::HOST,
            &assets,
            Some(crate::sherwood_hud::SherwoodHudDebug {
                layout,
                start_mission_offered: true,
                start_mission_enabled: true,
                confirmation: Some(crate::sherwood_hud::SherwoodConfirmation::StartMission),
                input_blocker: Some("campaign_map"),
            }),
        );
        let published = &debug["sherwood_hud"];
        assert_eq!(published["start_mission"]["x"], layout.start_mission.x);
        assert_eq!(published["start_mission"]["y"], layout.start_mission.y);
        assert_eq!(published["start_mission"]["w"], layout.start_mission.w);
        assert_eq!(published["start_mission"]["h"], layout.start_mission.h);
        assert_eq!(published["start_mission_offered"], true);
        assert_eq!(published["start_mission_enabled"], true);
        assert_eq!(published["confirmation"], "start_mission");
        // The blocker that suppresses HUD input collection this frame is
        // published verbatim, so a driver never presses into a frame the
        // rail will never see (H39 frozen-enabled shape).
        assert_eq!(published["input_blocker"], "campaign_map");

        // No interactive Sherwood surface: the field is explicitly null, not
        // an invented layout.
        let absent = snapshot_host_debug(
            &engine,
            &host.frontend,
            robin_engine::player_command::PlayerId::HOST,
            &assets,
            None,
        );
        assert_eq!(absent["sherwood_hud"], serde_json::Value::Null);
    }

    /// The published per-PC requirement coverage must answer exactly what the
    /// HUD gate and the Sherwood script answer, including the game's action
    /// aliases, so a driver never has to re-derive the profile rules.
    #[test]
    fn deployment_requirement_satisfactions_mirror_the_mission_gate() {
        use robin_engine::profiles::{Action, CharacterProfile, CharacterProfileIdx};

        let mut tuck = CharacterProfile::default();
        tuck.contextual_actions[0] = Action::Tie;
        assert_eq!(
            crate::http_server::diagnostics::requirement_satisfactions(
                &[0, 3],
                &[Action::Tie],
                CharacterProfileIdx(0),
                &tuck,
            ),
            vec!["character:0".to_string(), "action:Tie".to_string()]
        );
        let plain = CharacterProfile::default();
        assert!(
            crate::http_server::diagnostics::requirement_satisfactions(
                &[1],
                &[Action::Tie],
                CharacterProfileIdx(0),
                &plain,
            )
            .is_empty()
        );

        // The gate's alias: a man who can carry farmers can carry for
        // Little John.
        let mut carrier = CharacterProfile::default();
        carrier.contextual_actions[0] = Action::FarmerCarry;
        assert_eq!(
            crate::http_server::diagnostics::requirement_satisfactions(
                &[],
                &[Action::LittleJohnCarry],
                CharacterProfileIdx(1),
                &carrier,
            ),
            vec!["action:LittleJohnCarry".to_string()]
        );
    }
}
