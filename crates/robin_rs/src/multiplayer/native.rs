//! Native iroh (peer-to-peer QUIC) server / client for the
//! multiplayer transport.  Each external function spawns one OS
//! thread that owns a tokio runtime driving the iroh endpoint; the
//! game loop talks to it through [`super::NetChannels`].
//!
//! Peers are addressed by iroh endpoint id (a public key), not by
//! host:port.  Connectivity — hole punching, relay fallback, address
//! lookup — is handled entirely by iroh, so hosting needs no port
//! forwarding and no bind-address configuration.
//!
//! Each session runs over a single bidirectional QUIC stream per
//! peer, carrying length-prefixed [`NetMsg`] frames.  The joining
//! side opens the stream and sends `Hello`; the host answers
//! `Welcome` on the same stream.

mod peer_sessions;
use peer_sessions::PeerSessions;

mod server_dispatch;
#[cfg(test)]
use server_dispatch::validate_server_gameplay_outbound;
use server_dispatch::{announce_begin_sim, broadcast_input, run_server_outgoing_pump};
mod server_protocol;
use server_protocol::{
    PARKED_SEAT_BUDGET_MS, PendingSnapshotTransition, READY_BUDGET_MS, ReadyBarrier, ReadyDecision,
    SnapshotTransitions, transition_budget_ms,
};

#[cfg(test)]
use super::encode_msg;
use super::framing::{read_frame, write_frame};
use super::identity::{
    GAME_ALPN, bind_endpoint, bind_endpoint_with_relay, game_secret_key, parse_connect_addr,
};
use super::{
    AssetsDigestSlot, FrameCursor, INPUT_DELAY_FRAMES, InboundFramePolicy, InitialSnapshot,
    MultiplayerError, MultiplayerSessionId, NET_PROTOCOL_VERSION, NetEvent, NetMsg, NetOutbound,
};
use crate::distributed_mod::{
    DistributedModPackage, ValidatedDistributedMod, make_distributed_mod_offer,
};
use iroh::endpoint::{RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
// Non-poisoning mutex: a panicking worker must not turn every later
// lock of the shared peer state into a second panic.
#[cfg(test)]
use super::clock::checked_epoch_ms;
use super::clock::try_current_epoch_ms;
use parking_lot::Mutex;
use robin_engine::multiplayer::{BrowserPeerAuth, NetFatal, browser_seat_proof_message};
use robin_engine::player_command::{PlayerCommand, PlayerId, PlayerInput};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(20);

const HANDSHAKE_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
/// Finish queued reconnect/commit frames after reader authority is detached.
const TERMINAL_WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded host wait for each seat's snapshot commit frame to reach its stream
/// before the runtime closes the iroh endpoint. A connected peer writes this
/// tiny frame well within the window; a dead peer is released by the deadline.
const COMMIT_FRAME_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const CONTENT_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on the wait for a joining peer's content decision (`ContentRequest`
/// / `ContentReject`) after the host sends its offer. This is the
/// unauthenticated-to-decision wait a stalled joiner used to hold for the
/// full 30-minute transfer budget. 120 s (not 30 s) because first-use
/// admission in the honest menu flow puts an interactive consent dialog
/// between the offer and the request (`show_spellforge_consent` in
/// `preflight_host_content`); a player reading that dialog can legitimately
/// idle past 30 s. Post-preflight session setup and reconnects decide
/// immediately (no dialog), so they are not the risky path. The admission
/// semaphore, not this timeout, is the concurrent-load bound; this only
/// bounds how long one slot can sit idle.
const CONTENT_DECISION_TIMEOUT: Duration = Duration::from_secs(120);
/// Overall budget for a transfer a peer has actively committed to by
/// sending `ContentRequest`. Unchanged from the former decision timeout.
const CONTENT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CONTENT_READINESS_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Extra pre-seat admission slots beyond the expected seat count. The
/// allowance covers a content preflight (`ContentPrepared`, no seat) running
/// alongside joining peers and a retry overlapping its timed-out predecessor;
/// every future seat holder otherwise needs one slot from accept to seat
/// claim. Expected players is at most `MAX_MULTIPLAYER_PLAYERS` (5), so the
/// cap stays at most 7.
const ADMISSION_PREFLIGHT_ALLOWANCE: u32 = 2;
/// Floor so a 1–2 player host is not strangled by a single stalled retry.
const ADMISSION_PERMIT_MINIMUM: u32 = 4;

fn admission_permits_for(expected_players: u32) -> usize {
    expected_players
        .saturating_add(ADMISSION_PREFLIGHT_ALLOWANCE)
        .max(ADMISSION_PERMIT_MINIMUM) as usize
}
/// QUIC close code used for orderly application shutdown.
const CLOSE_GRACEFUL: u32 = 0;

/// Canonical validated package a host distributes before Welcome/snapshot.
#[derive(Clone, Debug)]
pub struct HostedModContent {
    validated: ValidatedDistributedMod,
    encoded: Arc<[u8]>,
}

impl HostedModContent {
    pub fn from_encoded(encoded: Vec<u8>) -> Result<Self, MultiplayerError> {
        let validated = DistributedModPackage::decode(&encoded).map_err(|error| {
            MultiplayerError::ContentMismatch(
                format!("validate hosted distributed mod: {error}").into(),
            )
        })?;
        Ok(Self {
            validated,
            encoded: Arc::from(encoded),
        })
    }

    fn offer(
        &self,
        host_endpoint_id: String,
    ) -> Result<robin_engine::multiplayer::DistributedModOffer, MultiplayerError> {
        make_distributed_mod_offer(&self.validated, self.encoded.len() as u64, host_endpoint_id)
            .map_err(|error| {
                MultiplayerError::ContentMismatch(
                    format!("build distributed-mod offer: {error}").into(),
                )
            })
    }
}

/// Explicit campaign lifetime, independent of each mission's QUIC endpoint.
/// Transport credentials are deliberately neither persisted nor reconstructed
/// by deserialization.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct MultiplayerCampaignSession {
    #[serde(skip)]
    state: Option<Arc<CampaignTransportState>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CampaignTransportState {
    #[serde(skip)]
    continuation: Mutex<Option<HostSessionContinuation>>,
    #[serde(skip)]
    server_active: AtomicBool,
    /// One iroh endpoint owned by the campaign, not by a mission. Bound on the
    /// first hosted mission and closed only at campaign teardown, so every
    /// mission keeps the same direct address and a joiner's frozen connect
    /// string stays valid across the handoff (D07 / H36).
    #[serde(skip)]
    endpoint: Mutex<Option<server::CampaignEndpoint>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CampaignServerLease {
    #[serde(skip)]
    state: Option<Arc<CampaignTransportState>>,
}

impl Drop for CampaignServerLease {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.server_active.store(false, Ordering::Release);
        }
    }
}

impl Default for MultiplayerCampaignSession {
    fn default() -> Self {
        Self {
            state: Some(Arc::new(CampaignTransportState {
                continuation: Mutex::new(None),
                server_active: AtomicBool::new(false),
                endpoint: Mutex::new(None),
            })),
        }
    }
}

impl MultiplayerCampaignSession {
    fn state(&self) -> &Arc<CampaignTransportState> {
        self.state
            .as_ref()
            .expect("decoded campaign has no live multiplayer authority")
    }

    /// The transport identity this install presents when joining a session.
    /// Derived from the durable install seed, so a process restart reclaims the
    /// same authenticated owner, and domain-separated from the host's key.
    pub(crate) fn client_transport_key(&self) -> Result<SecretKey, MultiplayerError> {
        crate::multiplayer::identity::client_secret_key()
    }

    pub(crate) fn discard_host_continuation(&self) -> Result<(), MultiplayerError> {
        let _lease = self.reserve_server()?;
        *self.state().continuation.lock() = None;
        Ok(())
    }

    fn reserve_server(&self) -> std::io::Result<CampaignServerLease> {
        self.state()
            .server_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                std::io::Error::other("campaign already owns an active mission transport")
            })?;
        Ok(CampaignServerLease {
            state: Some(Arc::clone(self.state())),
        })
    }
}

impl Drop for MultiplayerCampaignSession {
    fn drop(&mut self) {
        // Campaign teardown is the only owner allowed to close the socket: a
        // mission's ServerHandle::shutdown rotates dispatch and drains the
        // commit but deliberately leaves the endpoint bound (D07 / H36).
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let Some(endpoint) = state.endpoint.lock().take() else {
            return;
        };
        let _ = endpoint.shutdown_tx.send(true);
        if let Some(thread) = endpoint.runtime_thread
            && thread.join().is_err()
        {
            tracing::error!("campaign multiplayer endpoint runtime panicked during teardown");
        }
    }
}

/// One-shot campaign-local handoff between the old and replacement mission
/// transports. The outer campaign loop deliberately destroys each QUIC
/// endpoint at a load/restart boundary, but the authenticated session and its
/// seat ownership must survive that implementation detail.
#[derive(Clone)]
struct HostSessionContinuation {
    host_endpoint_id: EndpointId,
    session_id: MultiplayerSessionId,
    expected_players: u32,
    owner_seats: HashMap<PeerOwner, u8>,
    /// Age in milliseconds at handoff for owners whose seats were already
    /// parked (decision D-b). Owners active at handoff are absent and park
    /// at the handoff instant in the replacement transport. Ages, unlike
    /// raw monotonic timestamps, survive the transport clock reset.
    parked_age_ms: HashMap<PeerOwner, i64>,
    /// Admission policy of the session being handed off (decision D-a): a
    /// continued transport inherits it instead of re-deriving it from the
    /// replacement mission's configuration.
    invite_required: bool,
    relay_url: Option<iroh::RelayUrl>,
}

fn publish_host_session_continuation(
    state: &CampaignTransportState,
    continuation: HostSessionContinuation,
) {
    let mut slot = state.continuation.lock();
    if let Some(existing) = slot.as_mut()
        && existing.host_endpoint_id == continuation.host_endpoint_id
        && existing.session_id == continuation.session_id
    {
        // An owner active at this handoff parks now, discarding any age an
        // earlier publication recorded for it.
        for owner in continuation.owner_seats.keys() {
            if !continuation.parked_age_ms.contains_key(owner) {
                existing.parked_age_ms.remove(owner);
            }
        }
        existing.owner_seats.extend(continuation.owner_seats);
        for (owner, age) in continuation.parked_age_ms {
            existing
                .parked_age_ms
                .entry(owner)
                .and_modify(|current| *current = (*current).max(age))
                .or_insert(age);
        }
        existing.invite_required |= continuation.invite_required;
        return;
    }
    assert!(
        slot.is_none(),
        "another multiplayer continuation is pending"
    );
    *slot = Some(continuation);
}

fn pending_host_session_continuation(
    state: &CampaignTransportState,
    host_endpoint_id: EndpointId,
    expected_players: u32,
) -> Result<Option<HostSessionContinuation>, MultiplayerError> {
    let slot = state.continuation.lock();
    let Some(continuation) = slot.as_ref() else {
        return Ok(None);
    };
    if continuation.host_endpoint_id != host_endpoint_id {
        return Err(MultiplayerError::LocalState(
            "pending multiplayer continuation belongs to another host identity".into(),
        ));
    }
    if continuation.expected_players != expected_players {
        return Err(MultiplayerError::LocalState(format!(
            "continued multiplayer session expects {} players, replacement requested {expected_players}",
            continuation.expected_players
        ).into()));
    }
    Ok(slot.clone())
}

// ─── Framing ─────────────────────────────────────────────────────
// `write_frame`/`read_frame` are shared with the browser client in `framing`.

async fn read_frame_bounded_with_timeout(
    recv: &mut RecvStream,
    policy: InboundFramePolicy,
    timeout: Duration,
    phase: &'static str,
) -> Result<Option<NetMsg>, MultiplayerError> {
    tokio::time::timeout(timeout, read_frame(recv, policy))
        .await
        .map_err(|_| MultiplayerError::timeout(phase, timeout))?
}

async fn write_frame_with_timeout(
    send: &mut SendStream,
    msg: &NetMsg,
    timeout: Duration,
    phase: &'static str,
) -> Result<(), MultiplayerError> {
    tokio::time::timeout(timeout, write_frame(send, msg))
        .await
        .map_err(|_| MultiplayerError::timeout(phase, timeout))?
}

/// Bridge a std mpsc receiver (game loop side) onto a tokio unbounded
/// channel so async code can `select!` on it.  The bridge thread
/// exits when cancellation flips or either channel closes.
fn spawn_outgoing_bridge(
    name: &str,
    outgoing_rx: Receiver<NetOutbound>,
    cancellation: Arc<AtomicBool>,
) -> std::io::Result<(JoinHandle<()>, UnboundedReceiver<NetOutbound>)> {
    let (tx, rx) = unbounded_channel::<NetOutbound>();
    let handle = thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            while !cancellation.load(Ordering::Acquire) {
                let msg = match outgoing_rx.recv_timeout(WORKER_POLL_INTERVAL) {
                    Ok(msg) => msg,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if tx.send(msg).is_err() {
                    break;
                }
            }
        })?;
    Ok((handle, rx))
}

mod server;
pub use server::*;
mod client;
pub use client::*;

#[cfg(test)]
mod tests;
