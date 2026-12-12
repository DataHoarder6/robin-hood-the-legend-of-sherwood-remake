//! Native client: the iroh endpoint on a dedicated tokio thread. The session
//! state machine itself is shared with the browser in `client_session`.
use super::*;
use crate::multiplayer::MultiplayerError;
use crate::multiplayer::client_protocol::ClientConfig;
use crate::multiplayer::client_session::{
    self, ClientHandle, ClientSlots, ClientTimer, ClientTimings, ClientTransport, InitialHandshake,
    StartupFailure,
};
use robin_engine::multiplayer::NetFatal;
use std::future::Future;

// ─── Connect ─────────────────────────────────────────────────────

/// Connect to a multiplayer server and run the I/O thread.  `addr` is
/// the host's endpoint id (or a full endpoint-address connect string,
/// see [`parse_connect_addr`]).  Returns once the handshake
/// completes; the assigned seat is reported through `incoming_tx` as
/// a [`NetEvent::AssignedLocalSeat`].
///
/// This standalone entry point binds a fresh ephemeral campaign transport
/// identity.
pub fn connect_client(
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
) -> std::io::Result<ClientHandle> {
    connect_client_in_campaign(
        &MultiplayerCampaignSession::default(),
        addr,
        nickname,
        incoming_tx,
        outgoing_rx,
    )
}

pub fn connect_client_in_campaign(
    campaign: &MultiplayerCampaignSession,
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
) -> std::io::Result<ClientHandle> {
    connect_client_inner(
        campaign
            .client_transport_key()
            .map_err(std::io::Error::other)?,
        addr,
        nickname,
        incoming_tx,
        outgoing_rx,
        None,
    )
}

/// Join a host that requires an invitation (decision D-a) by presenting a
/// canonical `rhmp3` ticket. The native transport key signs the same
/// session/host/transport seat proof a browser durable key signs, so the
/// host validates this join exactly like a browser ticket join while
/// binding it to the QUIC-authenticated transport owner.
pub fn connect_client_in_campaign_with_ticket(
    campaign: &MultiplayerCampaignSession,
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
    join_code: impl AsRef<str>,
) -> std::io::Result<ClientHandle> {
    connect_client_inner(
        campaign
            .client_transport_key()
            .map_err(std::io::Error::other)?,
        addr,
        nickname,
        incoming_tx,
        outgoing_rx,
        Some(join_code.as_ref().to_string()),
    )
}

/// Explicit-key client entry used by transport tests.
#[cfg(test)]
pub fn connect_client_with_key(
    key: SecretKey,
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
) -> std::io::Result<ClientHandle> {
    connect_client_inner(key, addr, nickname, incoming_tx, outgoing_rx, None)
}

/// Explicit-key ticket client entry used by transport tests.
#[cfg(test)]
pub fn connect_client_with_key_and_ticket(
    key: SecretKey,
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
    join_code: impl AsRef<str>,
) -> std::io::Result<ClientHandle> {
    connect_client_inner(
        key,
        addr,
        nickname,
        incoming_tx,
        outgoing_rx,
        Some(join_code.as_ref().to_string()),
    )
}

pub(super) fn connect_client_inner(
    transport_key: SecretKey,
    addr: impl AsRef<str>,
    nickname: String,
    incoming_tx: Sender<NetEvent>,
    outgoing_rx: Receiver<NetOutbound>,
    join_code: Option<String>,
) -> std::io::Result<ClientHandle> {
    robin_engine::multiplayer::validate_display_name(&nickname).map_err(std::io::Error::other)?;
    let server_addr = parse_connect_addr(addr.as_ref()).map_err(std::io::Error::other)?;
    let join_ticket = match join_code.as_deref() {
        Some(code) => {
            Some(parse_native_join_ticket(code, server_addr.id).map_err(std::io::Error::other)?)
        }
        None => None,
    };
    let addr_display = addr.as_ref().to_string();
    let slots = ClientSlots::new();
    let slots_for_thread = slots.clone();
    let cancellation = Arc::clone(&slots.cancellation);
    let cancellation_for_thread = Arc::clone(&cancellation);
    let (handshake_tx, handshake_rx) = std::sync::mpsc::sync_channel(1);
    let (bridge_thread, mut outgoing_async_rx) = spawn_outgoing_bridge(
        "mp-client-outgoing-bridge",
        outgoing_rx,
        Arc::clone(&cancellation),
    )?;
    let io_thread = thread::Builder::new()
        .name("mp-client".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = handshake_tx
                        .send(Err(MultiplayerError::transport("build tokio runtime", e)));
                    return;
                }
            };
            rt.block_on(async move {
                run_client_io_async(
                    transport_key,
                    ClientConfig {
                        server_addr,
                        nickname,
                    },
                    join_ticket,
                    ClientIo {
                        incoming_tx,
                        outgoing_rx: &mut outgoing_async_rx,
                        slots: slots_for_thread,
                        initial_handshake_tx: handshake_tx,
                    },
                )
                .await;
            });
            cancellation_for_thread.store(true, Ordering::Release);
            if bridge_thread.join().is_err() {
                tracing::error!("multiplayer client outgoing bridge panicked");
            }
        })?;

    let initial = match handshake_rx.recv() {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            cancellation.store(true, Ordering::Release);
            let _ = io_thread.join();
            return Err(std::io::Error::other(err.context("initial handshake")));
        }
        Err(e) => {
            cancellation.store(true, Ordering::Release);
            let _ = io_thread.join();
            return Err(std::io::Error::other(MultiplayerError::transport(
                "initial handshake channel closed",
                e,
            )));
        }
    };
    match initial {
        InitialHandshake::Welcomed { seat, mission_seed } => tracing::info!(
            addr = %addr_display,
            ?seat,
            seed = mission_seed,
            "multiplayer client connected"
        ),
        InitialHandshake::ContentOffered { full_mod_sha256 } => tracing::info!(
            addr = %addr_display,
            full_mod_sha256 = %robin_engine::spellforge::hex_hash(&full_mod_sha256),
            "multiplayer client awaiting exact host-content admission"
        ),
    }

    Ok(ClientHandle::new(
        slots,
        Some(Box::new(move || {
            if io_thread.join().is_err() {
                tracing::error!("multiplayer client worker panicked during shutdown");
            }
        })),
    ))
}

/// A parsed native invitation: the exact ticket bytes to present, plus the
/// session and host the seat proof must bind. Parsing authenticates the
/// host-signed ticket and pins it to the host being dialed before any
/// thread starts.
#[derive(Clone, Debug)]
pub(super) struct NativeJoinTicket {
    code: String,
    session_id: [u8; 32],
    host_endpoint_id: EndpointId,
}

pub(super) fn parse_native_join_ticket(
    code: &str,
    dialed_host: EndpointId,
) -> Result<NativeJoinTicket, MultiplayerError> {
    let ticket = crate::multiplayer::join_ticket::BrowserJoinTicket::decode_authenticated(code)?;
    if ticket.payload().host_endpoint_id != dialed_host.to_string() {
        return Err(MultiplayerError::Invitation(
            "native join ticket was issued for a different host endpoint than the one being dialed"
                .into(),
        ));
    }
    Ok(NativeJoinTicket {
        code: code.to_string(),
        session_id: ticket.session_id()?,
        host_endpoint_id: dialed_host,
    })
}

/// Build the ticket presentation for one `Hello`. The durable key presented
/// is the transport endpoint id itself: the transport private key signs the
/// browser seat-proof message over (session, host, ephemeral transport
/// endpoint), which for a native client is its own endpoint. The host maps
/// this form back to the native owner (see `authenticate_peer`).
pub(super) fn native_ticket_auth(
    transport_key: &SecretKey,
    transport_endpoint_id: EndpointId,
    ticket: &NativeJoinTicket,
) -> BrowserPeerAuth {
    let message = browser_seat_proof_message(
        ticket.session_id,
        *ticket.host_endpoint_id.as_bytes(),
        *transport_endpoint_id.as_bytes(),
    );
    BrowserPeerAuth {
        join_code: ticket.code.clone(),
        durable_public_key: *transport_endpoint_id.as_bytes(),
        signature: transport_key.sign(&message).to_bytes().to_vec(),
    }
}

/// Channel ends and shared slots the native client I/O task uses to talk to
/// the game loop and its [`ClientHandle`]. The outbound receiver is borrowed:
/// its owner outlives the task so the outgoing bridge closes only after the
/// task has finished.
///
/// Not serde: live channel ends and shared slots.
pub(super) struct ClientIo<'a> {
    pub(super) incoming_tx: Sender<NetEvent>,
    pub(super) outgoing_rx: &'a mut UnboundedReceiver<NetOutbound>,
    pub(super) slots: ClientSlots,
    pub(super) initial_handshake_tx:
        std::sync::mpsc::SyncSender<Result<InitialHandshake, MultiplayerError>>,
}

/// Bind the endpoint and drive the shared client session on it until the
/// connection ends.
pub(super) async fn run_client_io_async(
    transport_key: SecretKey,
    config: ClientConfig,
    join_ticket: Option<NativeJoinTicket>,
    io: ClientIo<'_>,
) {
    let ClientIo {
        incoming_tx,
        outgoing_rx,
        slots,
        initial_handshake_tx,
    } = io;
    // Retained for seat-proof signing; the endpoint binds the same key, so
    // the signature proves possession of the QUIC-authenticated identity.
    let signing_key = transport_key.clone();
    let endpoint = match bind_endpoint(transport_key, GAME_ALPN).await {
        Ok(endpoint) => endpoint,
        Err(e) => {
            let _ = initial_handshake_tx.send(Err(e));
            return;
        }
    };

    let transport = NativeClientTransport {
        endpoint: &endpoint,
        config,
        transport_key: signing_key,
        join_ticket,
        initial_handshake_tx,
        cancellation: Arc::clone(&slots.cancellation),
    };
    client_session::run_client_io(&transport, outgoing_rx, incoming_tx, &slots).await;

    endpoint.close().await;
}

// ─── Transport ───────────────────────────────────────────────────

pub(super) struct NativeTimer;

impl ClientTimer for NativeTimer {
    fn sleep(duration: Duration) -> impl Future<Output = ()> {
        tokio::time::sleep(duration)
    }
}

pub(super) struct NativeClientTransport<'a> {
    endpoint: &'a Endpoint,
    config: ClientConfig,
    /// The transport identity key, retained to sign ticket seat proofs.
    transport_key: SecretKey,
    /// Invitation presented on every `Hello` (initial and reconnects) when
    /// this join carries a ticket; `None` is a bare native join.
    join_ticket: Option<NativeJoinTicket>,
    /// Unblocks [`connect_client_inner`] once the first handshake resolves.
    initial_handshake_tx: std::sync::mpsc::SyncSender<Result<InitialHandshake, MultiplayerError>>,
    cancellation: Arc<AtomicBool>,
}

impl ClientTransport for NativeClientTransport<'_> {
    type Timer = NativeTimer;
    type Outbound = UnboundedReceiver<NetOutbound>;

    const TIMINGS: ClientTimings = ClientTimings {
        handshake_frame: Some(HANDSHAKE_FRAME_TIMEOUT),
        initial_attempt: HANDSHAKE_FRAME_TIMEOUT,
        reconnect_attempt: HANDSHAKE_FRAME_TIMEOUT,
        reconnect_budget: client_session::RECONNECT_BUDGET,
        post_content_welcome: HANDSHAKE_FRAME_TIMEOUT,
        content_write: Some(CONTENT_TRANSFER_IDLE_TIMEOUT),
        content_chunk_idle: CONTENT_TRANSFER_IDLE_TIMEOUT,
        content_transfer: CONTENT_TRANSFER_TIMEOUT,
        content_decision: Some(CONTENT_DECISION_TIMEOUT),
        content_readiness: None,
    };
    const CANCELLED: &'static str = "transport cancelled";

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn endpoint(&self) -> &Endpoint {
        self.endpoint
    }

    fn server_addr(&self) -> &EndpointAddr {
        &self.config.server_addr
    }

    fn hello(&self) -> NetMsg {
        NetMsg::Hello {
            protocol_version: NET_PROTOCOL_VERSION,
            nickname: self.config.nickname.clone(),
            browser_auth: self
                .join_ticket
                .as_ref()
                .map(|ticket| native_ticket_auth(&self.transport_key, self.endpoint.id(), ticket)),
        }
    }

    fn expected_session(&self) -> Option<MultiplayerSessionId> {
        self.join_ticket
            .as_ref()
            .map(|ticket| MultiplayerSessionId(ticket.session_id))
    }

    async fn recv_outbound(outbound: &mut Self::Outbound) -> Option<NetOutbound> {
        outbound.recv().await
    }

    /// Throw away commands queued for a transport session whose prediction
    /// future has been abandoned. Replaying them after the next handshake
    /// would apply pre-disconnect input on top of the authoritative
    /// replacement snapshot.
    fn discard_outbound(outbound: &mut Self::Outbound) -> usize {
        let mut discarded = 0;
        while outbound.try_recv().is_ok() {
            discarded += 1;
        }
        discarded
    }

    fn initial_handshake_exhausted(last_error: MultiplayerError) -> MultiplayerError {
        last_error
    }

    fn publish_initial_handshake(&self, progress: InitialHandshake) -> Result<(), ()> {
        self.initial_handshake_tx.send(Ok(progress)).map_err(|_| ())
    }

    fn startup_failed(
        &self,
        slots: &ClientSlots,
        incoming: &Sender<NetEvent>,
        failure: StartupFailure,
        error: MultiplayerError,
    ) {
        slots.set_startup_error(error.clone());
        // Before content admission the blocked connect call reports the error;
        // once the offer was published the game hears it as a fatal event.
        if failure != StartupFailure::Admission {
            let _ = self.initial_handshake_tx.send(Err(error.clone()));
        }
        if failure != StartupFailure::Connect {
            let _ = incoming.send(NetEvent::Fatal(NetFatal::new(error)));
        }
    }

    async fn after_welcome(&self) -> Result<(), MultiplayerError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
