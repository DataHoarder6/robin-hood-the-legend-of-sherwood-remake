//! Serverless multiplayer matchmaking over iroh-gossip.
//!
//! There is no broker anywhere.  Every player who opens the
//! multiplayer menu joins one well-known gossip topic; peers for the
//! topic are found through the BitTorrent Mainline DHT (see
//! [`super::rendezvous`]), so no address, server, or environment
//! variable is ever configured.
//!
//! Hosts periodically broadcast their game as a [`GameListing`]
//! (soft state — listings expire when the announcements stop).
//! Joiners broadcast their intent to join; the host counts them.
//! When the host starts the game it broadcasts the start signal with
//! the synchronized `start_at_epoch_ms`, and everyone launches the
//! actual game session through the normal `--server` / `--connect`
//! path against the host's game endpoint id.
//!
//! Hosts sign each announcement and start signal with the durable game
//! identity key whose public half is the advertised endpoint id. Peers verify
//! that signature against the id in the listing, so a gossip peer cannot
//! publish a game under, or redirect a joined seat to, another endpoint.
//! Join/Leave remain unauthenticated presence hints — TODO: sign them with the
//! joining key if a peer faking a seat request ever matters.

#[cfg(not(target_arch = "wasm32"))]
use iroh::EndpointId;
#[cfg(not(target_arch = "wasm32"))]
use robin_run_protocol::{
    CanonicalError, PublicKey32, Signature64, authentication::verify_ed25519_strict_typed,
    canonical::domain_separated_bytes,
};
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, Sender};

pub const START_DELAY_MS: u64 = 1_500;

/// How often hosts re-announce and joiners re-signal, and how long
/// soft state lives without a refresh. The lease must outlast a DHT
/// bootstrap round: when gossip temporarily loses its neighbors, the
/// rendezvous lookup can take up to 15 seconds before the peer is joined
/// again. Expiring sooner makes a host announce a false player count while
/// the joiner still considers itself connected.
#[cfg(not(target_arch = "wasm32"))]
const BROADCAST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(not(target_arch = "wasm32"))]
const SOFT_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// One advertised game, as seen in the browser list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameListing {
    #[serde(default)]
    pub coop: robin_engine::coop::CoopRules,
    /// The host's game endpoint id — doubles as the game id and as
    /// what joiners pass to `--connect`.
    pub id: String,
    pub mission_id: u32,
    pub mission_name: String,
    /// Exact bounded content identity for a custom mission. Bytes travel only
    /// over the authenticated game connection after Start.
    #[serde(default)]
    pub host_content: Option<robin_engine::multiplayer::DistributedModOffer>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub players: u32,
    #[serde(default)]
    pub max_players: u32,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub start_at_epoch_ms: Option<u64>,
}

impl GameListing {
    /// The connect string joiners dial — the listing id *is* the
    /// host's game endpoint id.
    pub fn connect_addr(&self) -> &str {
        &self.id
    }
}

/// Whether a listing's rules can describe a lobby at all.
///
/// A campaign lobby names its mode and seat count and leaves the roster to the
/// host's campaign, so the predicate is the same for both modes; a listing whose
/// rules cannot be a lobby is dropped rather than shown as a game nobody can
/// launch. The host's own `publish_rules` refuses those words, so a peer only
/// ever sees this for a listing from a build that disagreed about them.
pub fn listing_is_launchable(game: &GameListing) -> bool {
    game.coop.validate().is_ok() && game.players <= 5
}

/// The launch handoff for a game the local player is part of.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinedGame {
    #[serde(default)]
    pub coop: robin_engine::coop::CoopRules,
    pub game_id: String,
    pub mission_id: u32,
    pub mission_name: String,
    #[serde(default)]
    pub host_content: Option<robin_engine::multiplayer::DistributedModOffer>,
    /// The host's game endpoint id — what joiners pass to `--connect`.
    pub connect_addr: String,
    #[serde(default = "default_expected_players")]
    pub expected_players: u32,
    #[serde(default)]
    pub start_at_epoch_ms: Option<u64>,
}

fn default_expected_players() -> u32 {
    1
}

/// Everything broadcast on the matchmaking topic.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TopicMsg {
    /// Host: my game exists, in this state, with this many players. The
    /// signature is by the key whose public half is `game.id`.
    Announce {
        game: GameListing,
        signature: Signature64,
    },
    /// Joiner: I want a seat in this game (repeated while waiting).
    Join {
        game_id: String,
        nickname: String,
        #[serde(default)]
        peer_id: String,
    },
    /// Joiner: I backed out.
    Leave {
        game_id: String,
        nickname: String,
        #[serde(default)]
        peer_id: String,
    },
    /// Host: the game starts — connect and be ready at `start_at`. Signed by
    /// the key named by `game.game_id` so the connect address cannot be
    /// redirected by another peer.
    Start {
        game: JoinedGame,
        signature: Signature64,
    },
}

/// Each refresh must have a distinct content hash: gossip suppresses repeated
/// payloads for longer than the lobby lease. Flattening keeps older peers able
/// to read the message while ignoring the extra nonce field.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Serialize, Deserialize)]
struct TopicBroadcast {
    #[serde(flatten)]
    message: TopicMsg,
    nonce: [u8; 16],
}

// The nonce exists to make each broadcast a distinct payload (gossip
// suppresses repeats), so it must come from ambient randomness: a seeded
// engine roll would repeat across clients. Matchmaking never reaches
// `Engine::perform_hourglass`, so it cannot desync the simulation.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_methods)]
fn encode_topic_broadcast(message: &TopicMsg) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&TopicBroadcast {
        message: message.clone(),
        nonce: rand::random(),
    })
}

// Separate domains keep a valid announcement signature from being reused as a
// start signal (or vice versa). Both end in the NUL `domain_separated_bytes`
// requires, and both bind the network protocol so a signature from a client on
// another protocol cannot be replayed into this version's lobby.
#[cfg(not(target_arch = "wasm32"))]
const ANNOUNCEMENT_DOMAIN: &[u8] = b"robinhood/matchmaking/announcement/v1\0";
#[cfg(not(target_arch = "wasm32"))]
const START_DOMAIN: &[u8] = b"robinhood/matchmaking/start/v1\0";

#[cfg(not(target_arch = "wasm32"))]
#[derive(Serialize)]
struct AnnouncementClaim<'a> {
    net_protocol: u32,
    game: &'a GameListing,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Serialize)]
struct StartClaim<'a> {
    net_protocol: u32,
    game: &'a JoinedGame,
}

#[cfg(not(target_arch = "wasm32"))]
fn announcement_bytes(game: &GameListing) -> Result<Vec<u8>, CanonicalError> {
    domain_separated_bytes(
        ANNOUNCEMENT_DOMAIN,
        &AnnouncementClaim {
            net_protocol: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            game,
        },
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn start_bytes(game: &JoinedGame) -> Result<Vec<u8>, CanonicalError> {
    domain_separated_bytes(
        START_DOMAIN,
        &StartClaim {
            net_protocol: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            game,
        },
    )
}

/// Sign a claim with a supplied game identity key. Production signs with the
/// install's durable key; tests pass generated keys to model other endpoints.
#[cfg(not(target_arch = "wasm32"))]
fn sign_announcement_with(
    game: &GameListing,
    key: &iroh::SecretKey,
) -> Result<Signature64, CanonicalError> {
    Ok(super::identity::sign_game_identity_claim(
        key,
        &announcement_bytes(game)?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn sign_start_with(
    game: &JoinedGame,
    key: &iroh::SecretKey,
) -> Result<Signature64, CanonicalError> {
    Ok(super::identity::sign_game_identity_claim(
        key,
        &start_bytes(game)?,
    ))
}

/// Build a signed announcement. An identity that cannot sign is an error: an
/// unsigned listing would be rejected by every peer, so never send one.
#[cfg(not(target_arch = "wasm32"))]
fn signed_announcement(game: &GameListing) -> Result<TopicMsg, String> {
    let key = super::identity::game_secret_key().map_err(|error| error.to_string())?;
    let signature = sign_announcement_with(game, &key)
        .map_err(|error| format!("canonical announcement bytes: {error}"))?;
    Ok(TopicMsg::Announce {
        game: game.clone(),
        signature,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn signed_start(game: &JoinedGame) -> Result<TopicMsg, String> {
    let key = super::identity::game_secret_key().map_err(|error| error.to_string())?;
    let signature =
        sign_start_with(game, &key).map_err(|error| format!("canonical start bytes: {error}"))?;
    Ok(TopicMsg::Start {
        game: game.clone(),
        signature,
    })
}

/// The advertised id *is* the signing key's public half. A signature that
/// verifies under a different key is a forgery, even if every other field is
/// copied from a genuine listing.
#[cfg(not(target_arch = "wasm32"))]
fn verify_announcement(game: &GameListing, signature: &Signature64) -> Result<(), String> {
    let endpoint = game
        .id
        .parse::<EndpointId>()
        .map_err(|error| format!("invalid advertised endpoint id `{}`: {error}", game.id))?;
    let key = PublicKey32::from_bytes(*endpoint.as_bytes());
    let claim = announcement_bytes(game)
        .map_err(|error| format!("canonical announcement bytes: {error}"))?;
    verify_ed25519_strict_typed(&key, signature, &claim)
        .map_err(|error| format!("announcement signature for `{}`: {error}", game.id))
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_start(game: &JoinedGame, signature: &Signature64) -> Result<(), String> {
    let endpoint = game
        .game_id
        .parse::<EndpointId>()
        .map_err(|error| format!("invalid start game endpoint id `{}`: {error}", game.game_id))?;
    let key = PublicKey32::from_bytes(*endpoint.as_bytes());
    let claim = start_bytes(game).map_err(|error| format!("canonical start bytes: {error}"))?;
    verify_ed25519_strict_typed(&key, signature, &claim)
        .map_err(|error| format!("start signature for `{}`: {error}", game.game_id))
}

/// Decode a gossip payload and authenticate every signed message before any
/// of it can enter the worker's soft state. Unsigned, altered and
/// wrong-key messages are refused here, not merely hidden in the UI.
#[cfg(not(target_arch = "wasm32"))]
fn decode_verified_topic_msg(bytes: &[u8]) -> Result<TopicMsg, String> {
    let message: TopicMsg = serde_json::from_slice(bytes)
        .map_err(|error| format!("decode matchmaking message: {error}"))?;
    match &message {
        TopicMsg::Announce { game, signature } => verify_announcement(game, signature)?,
        TopicMsg::Start { game, signature } => verify_start(game, signature)?,
        TopicMsg::Join { .. } | TopicMsg::Leave { .. } => {}
    }
    Ok(message)
}

#[derive(Debug, Clone)]
pub enum MatchmakingEvent {
    /// Fresh snapshot of every live listing.
    Games(Vec<GameListing>),
    /// The local player's game was created and is now being announced.
    Created(GameListing),
    /// The local player joined a game (start pending unless
    /// `start_at_epoch_ms` is already set).
    Joined(JoinedGame),
    /// The local host pressed Start.
    Started(JoinedGame),
    /// A listing the local player cares about changed.
    GameUpdated(GameListing),
    /// The host of the game the local player joined pressed Start.
    GameStarted(JoinedGame),
    /// Gossip swarm connectivity changed — `0` means still searching.
    Neighbors(usize),
    Error(String),
    Disconnected(String),
}

#[cfg(not(target_arch = "wasm32"))]
enum Command {
    Rules(robin_engine::coop::CoopRules),
    Create {
        mission_id: u32,
        mission_name: String,
        host_content: Option<robin_engine::multiplayer::DistributedModOffer>,
    },
    Join {
        game_id: String,
    },
    Leave,
    Start,
}

/// Live matchmaking session: membership in the game-discovery gossip
/// swarm plus the local player's hosting / joining state.  Dropping
/// it leaves the swarm (the hosted listing expires from everyone's
/// browser within [`SOFT_STATE_TTL`]).
#[cfg(not(target_arch = "wasm32"))]
pub struct MatchmakingSession {
    commands: Sender<Command>,
    events: Receiver<MatchmakingEvent>,
    command_worker_closed: std::cell::Cell<bool>,
}

#[cfg(not(target_arch = "wasm32"))]
impl MatchmakingSession {
    /// Join the matchmaking swarm.  Returns immediately; discovery
    /// progress arrives as [`MatchmakingEvent::Neighbors`] events.
    pub fn open(nickname: String) -> Result<Self, String> {
        open_native(nickname)
    }

    pub fn create_game(&self, mission_id: u32, mission_name: String) -> Result<(), String> {
        self.send(Command::Create {
            mission_id,
            mission_name,
            host_content: None,
        })
    }

    pub fn create_game_with_content(
        &self,
        mission_id: u32,
        mission_name: String,
        host_content: robin_engine::multiplayer::DistributedModOffer,
    ) -> Result<(), String> {
        host_content.validate()?;
        self.send(Command::Create {
            mission_id,
            mission_name,
            host_content: Some(host_content),
        })
    }

    pub fn join_game(&self, game_id: String) -> Result<(), String> {
        self.send(Command::Join { game_id })
    }

    pub fn leave_game(&self) -> Result<(), String> {
        self.send(Command::Leave)
    }

    pub fn set_rules(&self, rules: robin_engine::coop::CoopRules) -> Result<(), String> {
        rules.validate()?;
        self.send(Command::Rules(rules))
    }

    pub fn start_game(&self) -> Result<(), String> {
        self.send(Command::Start)
    }

    pub fn try_recv(&self) -> Result<Option<MatchmakingEvent>, String> {
        if self.command_worker_closed.get() {
            return Err("matchmaking command worker is closed".to_string());
        }
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("matchmaking worker is closed".to_string())
            }
        }
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.commands.send(command).map_err(|_| {
            self.command_worker_closed.set(true);
            "matchmaking session is closed".to_string()
        })
    }
}

/// Browser discovery is not implemented, so no live gossip session can exist.
/// Direct browser invites use the game transport instead of this session.
#[cfg(target_arch = "wasm32")]
pub enum MatchmakingSession {}

#[cfg(target_arch = "wasm32")]
impl MatchmakingSession {
    pub fn open(_nickname: String) -> Result<Self, String> {
        // TODO: wire browser gossip discovery into the wasm transport.
        Err("multiplayer matchmaking is not available in browser builds".to_string())
    }

    pub fn create_game(&self, _mission_id: u32, _mission_name: String) -> Result<(), String> {
        match *self {}
    }

    pub fn create_game_with_content(
        &self,
        _mission_id: u32,
        _mission_name: String,
        _host_content: robin_engine::multiplayer::DistributedModOffer,
    ) -> Result<(), String> {
        match *self {}
    }

    pub fn join_game(&self, _game_id: String) -> Result<(), String> {
        match *self {}
    }

    pub fn leave_game(&self) -> Result<(), String> {
        match *self {}
    }

    pub fn set_rules(&self, _rules: robin_engine::coop::CoopRules) -> Result<(), String> {
        match *self {}
    }

    pub fn start_game(&self) -> Result<(), String> {
        match *self {}
    }

    pub fn try_recv(&self) -> Result<Option<MatchmakingEvent>, String> {
        match *self {}
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn checked_start_epoch_ms(now_epoch_ms: u64) -> Result<u64, super::MultiplayerError> {
    now_epoch_ms.checked_add(START_DELAY_MS).ok_or_else(|| {
        super::MultiplayerError::LocalState(
            "matchmaking start timestamp exceeds the u64 Unix range".into(),
        )
    })
}

pub use super::clock::current_epoch_ms;
#[cfg(all(test, not(target_arch = "wasm32")))]
use super::clock::epoch_ms_at as native_epoch_ms_at;
#[cfg(not(target_arch = "wasm32"))]
use super::clock::try_current_epoch_ms;

#[cfg(not(target_arch = "wasm32"))]
fn open_native(nickname: String) -> Result<MatchmakingSession, String> {
    use std::sync::mpsc::channel;

    let (cmd_tx, cmd_rx) = channel::<Command>();
    let (event_tx, event_rx) = channel::<MatchmakingEvent>();
    std::thread::Builder::new()
        .name("mp-matchmaking".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = event_tx.send(MatchmakingEvent::Disconnected(format!(
                        "build tokio runtime: {e}"
                    )));
                    return;
                }
            };
            rt.block_on(native::run_worker(nickname, cmd_rx, event_tx));
        })
        .map_err(|e| format!("spawn matchmaking worker: {e}"))?;

    Ok(MatchmakingSession {
        command_worker_closed: std::cell::Cell::new(false),
        commands: cmd_tx,
        events: event_rx,
    })
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use crate::multiplayer::rendezvous::{ANNOUNCE_INTERVAL, TopicRendezvous};
    use futures::StreamExt;
    use iroh::EndpointId;
    use iroh_gossip::net::Gossip;
    use iroh_gossip::proto::TopicId;
    use sha2::Digest;
    use std::collections::HashMap;
    use std::sync::mpsc::TryRecvError;
    use std::time::Instant;

    /// Well-known topic every copy of the game rendezvouses on —
    /// public by design, the game list is public.
    const TOPIC: &str = "robinhood-legend-of-sherwood/matchmaking/0";

    const TICK: std::time::Duration = std::time::Duration::from_millis(250);

    /// Rendezvous-loop rounds between DHT re-bootstraps while the
    /// gossip swarm already has neighbors.  One round is one
    /// `rendezvous_loop` iteration (≈ [`ANNOUNCE_INTERVAL`], 30s, plus
    /// DHT round trips), so 4 rounds ≈ every 2 minutes the peer
    /// re-reads the DHT slot and joins a fresh, capped candidate set
    /// even when `neighbors > 0`.  This closes the eclipse where one
    /// answering (attacker) neighbor permanently suppresses
    /// re-bootstrap, without re-reading/joining on every announce
    /// round while the swarm is healthy.
    pub(crate) const REBOOTSTRAP_INTERVAL_TICKS: u64 = 4;

    /// Whether the rendezvous loop should re-read the DHT slot and
    /// ask gossip to join the returned candidates this round.
    ///
    /// Pure decision extracted for unit testing (the loop itself
    /// drives `TopicRendezvous`/`GossipSender`, neither unit-testable
    /// as-is).  The `neighbors == 0` fast path is preserved: an
    /// isolated peer re-bootstraps every round.  Otherwise it
    /// re-bootstraps once `ticks_since_last_bootstrap` reaches
    /// [`REBOOTSTRAP_INTERVAL_TICKS`].  Fan-out per round is bounded
    /// by the rendezvous cap (`bootstrap_ids` returns at most 64 ids).
    pub(crate) fn should_rebootstrap(neighbors: usize, ticks_since_last_bootstrap: u64) -> bool {
        neighbors == 0 || ticks_since_last_bootstrap >= REBOOTSTRAP_INTERVAL_TICKS
    }

    /// The local player's current involvement.
    enum Role {
        Browsing,
        Hosting {
            game: GameListing,
            /// Joiner nickname → last time their Join signal was seen.
            joiners: HashMap<String, Instant>,
            /// Start is held briefly so a Join datagram already in flight is
            /// included in the authoritative player count.
            start_requested: Option<Instant>,
            /// Set once Start was pressed.
            started: Option<JoinedGame>,
        },
        Joined {
            game_id: String,
        },
    }

    struct Worker {
        nickname: String,
        local_peer_id: String,
        role: Role,
        /// Live listings by game id, with the last refresh time.
        listings: HashMap<String, (GameListing, Instant)>,
        neighbors: usize,
        /// Mirrors `neighbors` for the DHT rendezvous task, which
        /// re-bootstraps immediately while the swarm is empty and
        /// periodically otherwise (see `should_rebootstrap`).
        neighbors_watch: tokio::sync::watch::Sender<usize>,
        events: Sender<MatchmakingEvent>,
        sender: iroh_gossip::api::GossipSender,
        last_broadcast: Instant,
        listings_dirty: bool,
    }

    pub(super) async fn run_worker(
        nickname: String,
        commands: std::sync::mpsc::Receiver<Command>,
        events: Sender<MatchmakingEvent>,
    ) {
        let endpoint = match crate::multiplayer::identity::bind_ephemeral_endpoint().await {
            Ok(endpoint) => endpoint,
            Err(e) => {
                // Matchmaking events carry menu text.
                let _ = events.send(MatchmakingEvent::Disconnected(e.to_string()));
                return;
            }
        };
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let router = iroh::protocol::Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .spawn();

        let local_id = endpoint.secret_key().public();
        let local_peer_id = local_id.to_string();
        let rendezvous = match TopicRendezvous::new(TOPIC, *local_id.as_bytes()) {
            Ok(rendezvous) => rendezvous,
            Err(e) => {
                let _ = events.send(MatchmakingEvent::Disconnected(format!(
                    "start matchmaking rendezvous: {e:#}"
                )));
                let _ = router.shutdown().await;
                endpoint.close().await;
                return;
            }
        };
        let topic_id = TopicId::from_bytes(sha2::Sha256::digest(TOPIC.as_bytes()).into());
        let bootstrap_ids = match rendezvous.bootstrap_ids().await {
            Ok(ids) => ids,
            Err(error) => {
                let _ = events.send(MatchmakingEvent::Disconnected(format!(
                    "read matchmaking rendezvous clock: {error:#}"
                )));
                let _ = router.shutdown().await;
                endpoint.close().await;
                return;
            }
        };
        let bootstrap: Vec<EndpointId> = bootstrap_ids
            .iter()
            .filter_map(|id| EndpointId::from_bytes(id).ok())
            .collect();
        tracing::debug!(
            peers = bootstrap.len(),
            "matchmaking rendezvous bootstrap ids from DHT"
        );
        let topic = match gossip.subscribe(topic_id, bootstrap).await {
            Ok(topic) => topic,
            Err(e) => {
                let _ = events.send(MatchmakingEvent::Disconnected(format!(
                    "join matchmaking topic: {e}"
                )));
                let _ = router.shutdown().await;
                endpoint.close().await;
                return;
            }
        };
        let (sender, mut receiver) = topic.split();
        let (neighbors_watch, neighbors_rx) = tokio::sync::watch::channel(0usize);
        // Keep announcing on the DHT (re-bootstrapping immediately
        // while the swarm is empty, periodically otherwise) in the
        // background.  The task dies with the worker's runtime.
        tokio::spawn(rendezvous_loop(rendezvous, sender.clone(), neighbors_rx));
        let _ = events.send(MatchmakingEvent::Neighbors(0));

        let mut worker = Worker {
            nickname,
            local_peer_id,
            role: Role::Browsing,
            listings: HashMap::new(),
            neighbors: 0,
            neighbors_watch,
            events,
            sender,
            last_broadcast: Instant::now() - BROADCAST_INTERVAL,
            listings_dirty: false,
        };

        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        'session: loop {
            tokio::select! {
                event = receiver.next() => {
                    match event {
                        Some(Ok(event)) => worker.handle_gossip_event(event).await,
                        Some(Err(e)) => {
                            let _ = worker.events.send(MatchmakingEvent::Disconnected(format!(
                                "matchmaking gossip stream ended: {e}"
                            )));
                            break 'session;
                        }
                        None => {
                            let _ = worker.events.send(MatchmakingEvent::Disconnected(
                                "matchmaking gossip stream closed".to_string(),
                            ));
                            break 'session;
                        }
                    }
                }
                _ = ticker.tick() => {
                    loop {
                        match commands.try_recv() {
                            Ok(command) => {
                                if !worker.handle_command(command).await {
                                    break 'session;
                                }
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => break 'session,
                        }
                    }
                    worker.tick().await;
                }
            }
        }

        // Tell the swarm we're gone before dropping the endpoint so
        // the soft state clears faster than the TTL.
        if let Role::Joined { game_id } = &worker.role {
            worker
                .broadcast(&TopicMsg::Leave {
                    game_id: game_id.clone(),
                    nickname: worker.nickname.clone(),
                    peer_id: worker.local_peer_id.clone(),
                })
                .await;
        }
        let _ = router.shutdown().await;
        endpoint.close().await;
        tracing::info!("matchmaking worker stopped");
    }

    impl Worker {
        async fn broadcast(&self, msg: &TopicMsg) {
            let bytes = match encode_topic_broadcast(msg) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::error!("encode matchmaking message: {e}");
                    return;
                }
            };
            if let Err(e) = self.sender.broadcast(bytes.into()).await {
                tracing::debug!("matchmaking broadcast failed (no neighbors yet?): {e}");
            }
        }

        /// Sign and broadcast a host announcement. A key that cannot sign is
        /// reported instead of silently emitting a listing no peer will trust.
        async fn announce(&self, game: &GameListing) {
            match signed_announcement(game) {
                Ok(message) => self.broadcast(&message).await,
                Err(error) => {
                    tracing::error!("sign matchmaking announcement: {error}");
                    let _ = self.events.send(MatchmakingEvent::Error(error));
                }
            }
        }

        /// Sign and broadcast the start signal: its connect address is the
        /// endpoint id the verified announcement already advertised.
        async fn start_signal(&self, game: &JoinedGame) {
            match signed_start(game) {
                Ok(message) => self.broadcast(&message).await,
                Err(error) => tracing::error!("sign matchmaking start signal: {error}"),
            }
        }

        async fn handle_gossip_event(&mut self, event: iroh_gossip::api::Event) {
            use iroh_gossip::api::Event;
            match event {
                Event::Received(msg) => match decode_verified_topic_msg(&msg.content) {
                    Ok(msg) => self.handle_topic_msg(msg),
                    Err(e) => {
                        tracing::warn!("rejected matchmaking message: {e}");
                    }
                },
                Event::NeighborUp(_) => {
                    self.neighbors = self.neighbors.saturating_add(1);
                    let _ = self.neighbors_watch.send(self.neighbors);
                    let _ = self
                        .events
                        .send(MatchmakingEvent::Neighbors(self.neighbors));
                }
                Event::NeighborDown(_) => {
                    self.neighbors = self.neighbors.saturating_sub(1);
                    let _ = self.neighbors_watch.send(self.neighbors);
                    let _ = self
                        .events
                        .send(MatchmakingEvent::Neighbors(self.neighbors));
                }
                Event::Lagged => {
                    tracing::warn!("matchmaking gossip lagged; soft state will resync");
                }
            }
        }

        fn handle_topic_msg(&mut self, msg: TopicMsg) {
            match msg {
                TopicMsg::Announce { game, signature: _ } => {
                    if !listing_is_launchable(&game) {
                        return;
                    }
                    self.listings
                        .insert(game.id.clone(), (game.clone(), Instant::now()));
                    self.listings_dirty = true;
                    match &self.role {
                        Role::Joined { game_id } if *game_id == game.id => {
                            // The host's announce doubles as the start
                            // signal in case the Start broadcast was
                            // missed.
                            if game.state == "started" && game.start_at_epoch_ms.is_some() {
                                let _ = self.events.send(MatchmakingEvent::GameStarted(
                                    joined_from_listing(&game, game.players),
                                ));
                            } else {
                                let _ = self.events.send(MatchmakingEvent::GameUpdated(game));
                            }
                        }
                        _ => {}
                    }
                }
                TopicMsg::Join {
                    game_id,
                    nickname,
                    peer_id,
                } => {
                    let joiner_id = if peer_id.is_empty() {
                        nickname
                    } else {
                        peer_id.clone()
                    };
                    if let Role::Hosting { game, joiners, .. } = &mut self.role
                        && game.id == game_id
                        && peer_id != self.local_peer_id
                        && (joiners.contains_key(&joiner_id) || joiners.len() < 4)
                    {
                        joiners.insert(joiner_id, Instant::now());
                        game.players = 1 + joiners.len() as u32;
                        let _ = self
                            .events
                            .send(MatchmakingEvent::GameUpdated(game.clone()));
                    }
                }
                TopicMsg::Leave {
                    game_id,
                    nickname,
                    peer_id,
                } => {
                    let joiner_id = if peer_id.is_empty() {
                        nickname
                    } else {
                        peer_id
                    };
                    if let Role::Hosting { game, joiners, .. } = &mut self.role
                        && game.id == game_id
                    {
                        joiners.remove(&joiner_id);
                    }
                }
                TopicMsg::Start { game, signature: _ } => {
                    if let Role::Joined { game_id } = &self.role
                        && *game_id == game.game_id
                    {
                        let _ = self.events.send(MatchmakingEvent::GameStarted(game));
                    }
                }
            }
        }

        /// Returns `false` when the worker should shut down.
        async fn handle_command(&mut self, command: Command) -> bool {
            match command {
                Command::Rules(rules) => {
                    if let Role::Hosting { game, .. } = &mut self.role
                        && game.state == "waiting"
                    {
                        game.coop = rules;
                        let game = game.clone();
                        self.announce(&game).await;
                        let _ = self.events.send(MatchmakingEvent::GameUpdated(game));
                    }
                }
                Command::Create {
                    mission_id,
                    mission_name,
                    host_content,
                } => {
                    let id = match crate::multiplayer::identity::local_endpoint_id_string() {
                        Ok(id) => id,
                        Err(e) => {
                            let _ = self.events.send(MatchmakingEvent::Error(e.to_string()));
                            return true;
                        }
                    };
                    let game = GameListing {
                        coop: Default::default(),
                        id,
                        mission_id,
                        mission_name,
                        host_content,
                        host: self.nickname.clone(),
                        players: 1,
                        max_players: 5,
                        state: "waiting".to_string(),
                        start_at_epoch_ms: None,
                    };
                    self.role = Role::Hosting {
                        game: game.clone(),
                        joiners: HashMap::new(),
                        start_requested: None,
                        started: None,
                    };
                    self.announce(&game).await;
                    self.last_broadcast = Instant::now();
                    let _ = self.events.send(MatchmakingEvent::Created(game));
                }
                Command::Join { game_id } => {
                    let Some((listing, _)) = self.listings.get(&game_id) else {
                        let _ = self.events.send(MatchmakingEvent::Error(format!(
                            "game `{game_id}` is no longer advertised"
                        )));
                        return true;
                    };
                    let joined = joined_from_listing(listing, listing.players.saturating_add(1));
                    self.role = Role::Joined {
                        game_id: game_id.clone(),
                    };
                    self.broadcast(&TopicMsg::Join {
                        game_id,
                        nickname: self.nickname.clone(),
                        peer_id: self.local_peer_id.clone(),
                    })
                    .await;
                    self.last_broadcast = Instant::now();
                    let _ = self.events.send(MatchmakingEvent::Joined(joined));
                }
                Command::Leave => {
                    if let Role::Joined { game_id } = &self.role {
                        self.broadcast(&TopicMsg::Leave {
                            game_id: game_id.clone(),
                            nickname: self.nickname.clone(),
                            peer_id: self.local_peer_id.clone(),
                        })
                        .await;
                    }
                    // A host backing out simply stops announcing; the
                    // listing expires from every browser via the TTL.
                    self.role = Role::Browsing;
                }
                Command::Start => {
                    // Gossip Join messages and UI commands are serviced by
                    // the same worker. Give an in-flight Join a chance to be
                    // received before fixing the session's seat count.
                    if let Role::Hosting {
                        start_requested,
                        started,
                        ..
                    } = &mut self.role
                    {
                        if started.is_some() {
                            return true;
                        }
                        if start_requested.is_none() {
                            *start_requested = Some(Instant::now());
                            return true;
                        }
                    }
                    let (joined, announce) = {
                        let Role::Hosting {
                            game,
                            joiners,
                            start_requested,
                            started,
                        } = &mut self.role
                        else {
                            let _ = self.events.send(MatchmakingEvent::Error(
                                "only a hosting player can start the game".to_string(),
                            ));
                            return true;
                        };
                        *start_requested = None;
                        let start_at_epoch_ms = match try_current_epoch_ms()
                            .map_err(crate::multiplayer::MultiplayerError::from)
                            .and_then(checked_start_epoch_ms)
                        {
                            Ok(start_at_epoch_ms) => start_at_epoch_ms,
                            Err(error) => {
                                let _ = self.events.send(MatchmakingEvent::Error(format!(
                                    "cannot start multiplayer game: {error}"
                                )));
                                return true;
                            }
                        };
                        let coop = robin_engine::coop::CoopRules {
                            players: (1 + joiners.len()) as u8,
                            ..game.coop
                        };
                        if let Err(error) = coop.validate() {
                            let _ = self.events.send(MatchmakingEvent::Error(error));
                            return true;
                        }
                        game.coop = coop;
                        game.state = "started".to_string();
                        game.start_at_epoch_ms = Some(start_at_epoch_ms);
                        game.players = 1 + joiners.len() as u32;
                        let joined = joined_from_listing(game, game.players);
                        *started = Some(joined.clone());
                        (joined, game.clone())
                    };
                    // Send the explicit signal several times right away
                    // (gossip is fire-and-forget); the periodic
                    // started-state Announce is the fallback path.
                    for _ in 0..3 {
                        self.start_signal(&joined).await;
                    }
                    self.announce(&announce).await;
                    self.last_broadcast = Instant::now();
                    let _ = self.events.send(MatchmakingEvent::Started(joined));
                }
            }
            true
        }

        async fn tick(&mut self) {
            let now = Instant::now();

            let start_due = matches!(
                &self.role,
                Role::Hosting {
                    start_requested: Some(requested),
                    started: None,
                    ..
                } if now.duration_since(*requested) >= std::time::Duration::from_millis(750)
            );
            if start_due {
                self.handle_command(Command::Start).await;
            }

            // Expire listings that stopped being announced.
            let before = self.listings.len();
            self.listings
                .retain(|_, (_, seen)| now.duration_since(*seen) < SOFT_STATE_TTL);
            if self.listings.len() != before {
                self.listings_dirty = true;
            }

            if now.duration_since(self.last_broadcast) >= BROADCAST_INTERVAL {
                self.last_broadcast = now;
                let mut outgoing: Vec<TopicMsg> = Vec::new();
                match &mut self.role {
                    Role::Browsing => {}
                    Role::Hosting {
                        game,
                        joiners,
                        start_requested: _,
                        started,
                    } => {
                        joiners.retain(|_, seen| now.duration_since(*seen) < SOFT_STATE_TTL);
                        let players = 1 + joiners.len() as u32;
                        if players != game.players {
                            game.players = players;
                            let _ = self
                                .events
                                .send(MatchmakingEvent::GameUpdated(game.clone()));
                        }
                        match signed_announcement(game) {
                            Ok(message) => outgoing.push(message),
                            Err(error) => {
                                tracing::error!("sign matchmaking announcement: {error}");
                                let _ = self.events.send(MatchmakingEvent::Error(error));
                            }
                        }
                        if let Some(joined) = started {
                            match signed_start(joined) {
                                Ok(message) => outgoing.push(message),
                                Err(error) => {
                                    tracing::error!("sign matchmaking start signal: {error}");
                                }
                            }
                        }
                    }
                    Role::Joined { game_id } => {
                        outgoing.push(TopicMsg::Join {
                            game_id: game_id.clone(),
                            nickname: self.nickname.clone(),
                            peer_id: self.local_peer_id.clone(),
                        });
                    }
                }
                for msg in &outgoing {
                    self.broadcast(msg).await;
                }
            }

            if self.listings_dirty {
                self.listings_dirty = false;
                let mut games: Vec<GameListing> = self
                    .listings
                    .values()
                    .map(|(game, _)| game.clone())
                    .collect();
                games.sort_by(|a, b| a.id.cmp(&b.id));
                let _ = self.events.send(MatchmakingEvent::Games(games));
            }
        }
    }

    /// Background DHT presence: keep the local endpoint id announced in
    /// the rendezvous slot, and keep pulling fresh ids from the DHT
    /// and asking gossip to join them — every round while the swarm
    /// has no neighbors, and periodically (every
    /// [`REBOOTSTRAP_INTERVAL_TICKS`] rounds, reusing this loop's
    /// [`ANNOUNCE_INTERVAL`] cadence) even when it has some, so one
    /// answering neighbor cannot permanently suppress re-bootstrap.
    /// `bootstrap_ids` is capped (≤64 ids), bounding `join_peers`
    /// fan-out per round.  Runs until the worker's runtime is dropped.
    async fn rendezvous_loop(
        rendezvous: TopicRendezvous,
        sender: iroh_gossip::api::GossipSender,
        neighbors: tokio::sync::watch::Receiver<usize>,
    ) {
        // Start due, so the first round re-reads the DHT regardless of
        // any neighbor that races ahead of this task.
        let mut ticks_since_bootstrap = REBOOTSTRAP_INTERVAL_TICKS;
        loop {
            if let Err(e) = rendezvous.announce().await {
                tracing::debug!("matchmaking rendezvous announce failed: {e:#}");
            }
            ticks_since_bootstrap = ticks_since_bootstrap.saturating_add(1);
            if should_rebootstrap(*neighbors.borrow(), ticks_since_bootstrap) {
                ticks_since_bootstrap = 0;
                let bootstrap_ids = match rendezvous.bootstrap_ids().await {
                    Ok(ids) => ids,
                    Err(error) => {
                        tracing::debug!(
                            "matchmaking rendezvous clock unavailable; skipping DHT bootstrap: {error:#}"
                        );
                        tokio::time::sleep(ANNOUNCE_INTERVAL).await;
                        continue;
                    }
                };
                let ids: Vec<EndpointId> = bootstrap_ids
                    .iter()
                    .filter_map(|id| EndpointId::from_bytes(id).ok())
                    .collect();
                if !ids.is_empty()
                    && let Err(e) = sender.join_peers(ids).await
                {
                    tracing::debug!("matchmaking rendezvous join_peers failed: {e}");
                }
            }
            tokio::time::sleep(ANNOUNCE_INTERVAL).await;
        }
    }

    fn joined_from_listing(listing: &GameListing, expected_players: u32) -> JoinedGame {
        JoinedGame {
            coop: robin_engine::coop::CoopRules {
                players: expected_players as u8,
                ..listing.coop
            },
            game_id: listing.id.clone(),
            mission_id: listing.mission_id,
            mission_name: listing.mission_name.clone(),
            host_content: listing.host_content.clone(),
            connect_addr: listing.id.clone(),
            expected_players,
            start_at_epoch_ms: listing.start_at_epoch_ms,
        }
    }
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use super::{TopicMsg, encode_topic_broadcast};

    #[test]
    fn fresh_lobby_broadcasts_preserve_legacy_message_decoding() {
        let message = TopicMsg::Join {
            game_id: "host".into(),
            nickname: "Player".into(),
            peer_id: "peer".into(),
        };
        let first = encode_topic_broadcast(&message).unwrap();
        let second = encode_topic_broadcast(&message).unwrap();
        assert_ne!(first, second);
        for bytes in [first, second, serde_json::to_vec(&message).unwrap()] {
            let decoded: TopicMsg = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                serde_json::to_value(decoded).unwrap(),
                serde_json::to_value(&message).unwrap()
            );
        }
    }

    #[test]
    fn lobby_refreshes_survive_gossip_deduplication_past_the_lease() {
        use iroh_gossip::proto::{
            Scope,
            topic::{Command, Event, InEvent, OutEvent, State},
        };
        use std::collections::VecDeque;

        // Drive the actual gossip protocol with an in-memory two-peer link.
        // Stable eager delivery does not require timers or public discovery.
        fn deliver(
            peers: &mut [State<u64, rand::rngs::ThreadRng>; 2],
            input: InEvent<u64>,
            now: tokio::time::Instant,
        ) -> usize {
            let mut queue = VecDeque::from([(0usize, input)]);
            let mut received = 0;
            let mut steps = 0;
            while let Some((source, input)) = queue.pop_front() {
                steps += 1;
                assert!(steps < 1000, "gossip message exchange did not settle");
                for output in peers[source].handle(input, now).collect::<Vec<_>>() {
                    match output {
                        OutEvent::SendMessage(target, message) => queue.push_back((
                            target as usize,
                            InEvent::RecvMessage(source as u64, message),
                        )),
                        OutEvent::EmitEvent(Event::Received(_)) if source == 1 => received += 1,
                        _ => {}
                    }
                }
            }
            received
        }

        let message = TopicMsg::Join {
            game_id: "host".into(),
            nickname: "Player".into(),
            peer_id: "peer".into(),
        };
        for fresh in [false, true] {
            let mut peers = [
                State::new(0, None, Default::default()),
                State::new(1, None, Default::default()),
            ];
            let start = tokio::time::Instant::now();
            deliver(&mut peers, InEvent::Command(Command::Join(vec![1])), start);
            let mut received = 0;
            // Run beyond the 60-second lease, still within gossip's 90-second
            // duplicate retention. Repeated legacy messages arrive only once.
            for tick in 0..36 {
                let bytes = if fresh {
                    encode_topic_broadcast(&message).unwrap()
                } else {
                    serde_json::to_vec(&message).unwrap()
                };
                received += deliver(
                    &mut peers,
                    InEvent::Command(Command::Broadcast(bytes.into(), Scope::Swarm)),
                    start + super::BROADCAST_INTERVAL * tick,
                );
            }
            assert_eq!(received, if fresh { 36 } else { 1 });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn worker_closure_is_distinct_from_idle_and_commands_fail() {
        let (commands, receiver) = std::sync::mpsc::channel();
        let (sender, events) = std::sync::mpsc::channel();
        let session = super::MatchmakingSession {
            commands,
            events,
            command_worker_closed: std::cell::Cell::new(false),
        };
        assert!(session.try_recv().unwrap().is_none());
        sender.send(super::MatchmakingEvent::Neighbors(1)).unwrap();
        drop(sender);
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(super::MatchmakingEvent::Neighbors(1))
        ));
        assert!(session.try_recv().is_err());
        drop(receiver);
        assert!(session.start_game().is_err());
        assert!(session.leave_game().is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn failed_command_closes_poll_even_if_event_sender_stays_alive() {
        let (commands, receiver) = std::sync::mpsc::channel();
        let (_sender, events) = std::sync::mpsc::channel();
        let session = super::MatchmakingSession {
            commands,
            events,
            command_worker_closed: std::cell::Cell::new(false),
        };
        assert!(session.try_recv().unwrap().is_none());
        drop(receiver);
        assert!(session.start_game().is_err());
        assert!(session.try_recv().is_err());
    }

    use super::*;

    #[test]
    fn should_rebootstrap_keeps_fast_path_and_repeats_with_neighbors() {
        use super::native::{REBOOTSTRAP_INTERVAL_TICKS, should_rebootstrap};

        // Fast path preserved: isolated peer re-bootstraps every round.
        assert!(should_rebootstrap(0, 0));
        assert!(should_rebootstrap(0, REBOOTSTRAP_INTERVAL_TICKS));
        // With neighbors (even a single answering attacker neighbor),
        // re-bootstrap is suppressed only until the periodic tick threshold.
        assert!(!should_rebootstrap(1, 0));
        assert!(!should_rebootstrap(1, REBOOTSTRAP_INTERVAL_TICKS - 1));
        assert!(should_rebootstrap(1, REBOOTSTRAP_INTERVAL_TICKS));
        assert!(should_rebootstrap(3, REBOOTSTRAP_INTERVAL_TICKS + 10));
    }

    #[test]
    fn topic_messages_roundtrip_json() {
        let key = signing_key(0x21);
        let listing = listing_advertising(&key);
        let announce = TopicMsg::Announce {
            game: listing.clone(),
            signature: sign_listing(&listing, &key),
        };
        let bytes = serde_json::to_vec(&announce).expect("encode");
        match verified_decode(&bytes).expect("decode") {
            TopicMsg::Announce { game, .. } => {
                assert_eq!(game.id, listing.id);
                assert_eq!(game.players, 1);
            }
            other => panic!("wrong variant {other:?}"),
        }
    }

    // The advertised endpoint id is the host's durable game identity. These
    // fixtures exercise the claim that no peer can publish or redirect a game
    // under an endpoint whose key it does not hold.
    fn signing_key(byte: u8) -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&[byte; 32])
    }

    fn listing_advertising(key: &iroh::SecretKey) -> GameListing {
        GameListing {
            coop: Default::default(),
            id: key.public().to_string(),
            mission_id: 7,
            mission_name: "Dem_Lei_MP".into(),
            host_content: None,
            host: "honest host".into(),
            players: 1,
            max_players: 5,
            state: "waiting".into(),
            start_at_epoch_ms: None,
        }
    }

    fn sign_listing(game: &GameListing, key: &iroh::SecretKey) -> robin_run_protocol::Signature64 {
        super::sign_announcement_with(game, key).expect("sign test listing")
    }

    fn joined_for(game: &GameListing) -> JoinedGame {
        JoinedGame {
            coop: game.coop.clone(),
            game_id: game.id.clone(),
            mission_id: game.mission_id,
            mission_name: game.mission_name.clone(),
            host_content: game.host_content.clone(),
            connect_addr: game.id.clone(),
            expected_players: game.players,
            start_at_epoch_ms: game.start_at_epoch_ms,
        }
    }

    fn sign_joined(joined: &JoinedGame, key: &iroh::SecretKey) -> robin_run_protocol::Signature64 {
        super::sign_start_with(joined, key).expect("sign test start")
    }

    fn verified_decode(bytes: &[u8]) -> Result<TopicMsg, String> {
        super::decode_verified_topic_msg(bytes)
    }

    #[test]
    fn honest_announcement_is_accepted_when_signature_matches_advertised_id() {
        let key = signing_key(1);
        let game = listing_advertising(&key);
        let signature = sign_listing(&game, &key);
        let bytes = encode_topic_broadcast(&TopicMsg::Announce {
            game: game.clone(),
            signature,
        })
        .expect("encode");
        match verified_decode(&bytes).expect("honest announcement passes verification") {
            TopicMsg::Announce {
                game: decoded,
                signature: decoded_signature,
            } => {
                assert_eq!(decoded.id, game.id);
                assert_eq!(decoded_signature, signature);
            }
            other => panic!("wrong variant {other:?}"),
        }
    }

    #[test]
    fn forged_announcement_under_another_endpoint_id_is_rejected() {
        let host = signing_key(1);
        let victim = signing_key(2);
        let game = listing_advertising(&host);
        let signature = sign_listing(&game, &host);
        let mut forged = game;
        forged.id = victim.public().to_string();
        let bytes = encode_topic_broadcast(&TopicMsg::Announce {
            game: forged,
            signature,
        })
        .expect("encode");
        let error = verified_decode(&bytes).expect_err("listing signed by another key must fail");
        assert!(
            error.contains("signature"),
            "expected a signature failure, got {error}"
        );
    }

    #[test]
    fn announcement_signature_binds_every_advertised_field() {
        let key = signing_key(3);
        let game = listing_advertising(&key);
        let signature = sign_listing(&game, &key);
        for mutate in [
            |g: &mut GameListing| g.mission_id += 1,
            |g: &mut GameListing| g.players += 1,
            |g: &mut GameListing| g.state = "started".into(),
            |g: &mut GameListing| g.host.push('!'),
            |g: &mut GameListing| g.start_at_epoch_ms = Some(1),
        ] {
            let mut altered = game.clone();
            mutate(&mut altered);
            let bytes = encode_topic_broadcast(&TopicMsg::Announce {
                game: altered,
                signature,
            })
            .expect("encode");
            assert!(
                verified_decode(&bytes).is_err(),
                "altered listing was accepted"
            );
        }
    }

    #[test]
    fn unsigned_announcement_is_rejected() {
        let key = signing_key(4);
        let game = listing_advertising(&key);
        let mut value = serde_json::to_value(&TopicMsg::Announce {
            game: game.clone(),
            signature: sign_listing(&game, &key),
        })
        .expect("json");
        value.as_object_mut().expect("object").remove("signature");
        let bytes = serde_json::to_vec(&value).expect("encode");
        assert!(
            verified_decode(&bytes).is_err(),
            "unsigned listing was accepted"
        );
    }

    #[test]
    fn forged_start_cannot_redirect_a_joined_game() {
        let host = signing_key(5);
        let victim = signing_key(6);
        let mut joined = joined_for(&listing_advertising(&host));
        let signature = sign_joined(&joined, &host);
        joined.connect_addr = victim.public().to_string();
        let bytes = encode_topic_broadcast(&TopicMsg::Start {
            game: joined,
            signature,
        })
        .expect("encode");
        assert!(
            verified_decode(&bytes).is_err(),
            "a start signal redirecting a joined game was accepted"
        );
    }

    #[test]
    fn epoch_conversion_rejects_pre_epoch_clocks() {
        let before_epoch = std::time::UNIX_EPOCH
            .checked_sub(std::time::Duration::from_millis(1))
            .expect("one millisecond before Unix epoch is representable");
        let error = native_epoch_ms_at(before_epoch).expect_err("pre-epoch clock must fail");
        assert!(
            error.to_string().contains("precedes the Unix epoch"),
            "{error}"
        );
    }

    #[test]
    fn epoch_conversion_preserves_milliseconds() {
        let after_epoch = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_234);
        assert_eq!(native_epoch_ms_at(after_epoch).expect("valid clock"), 1_234);
    }

    #[test]
    fn start_timestamp_rejects_overflow_instead_of_saturating() {
        let error = checked_start_epoch_ms(u64::MAX)
            .expect_err("overflowing matchmaking start time must fail");
        assert!(
            error.to_string().contains("exceeds the u64 Unix range"),
            "{error}"
        );
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod browser_tests {
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn discovery_rejects_open_without_creating_a_session() {
        match super::MatchmakingSession::open("Browser player".into()) {
            Err(error) => assert_eq!(
                error,
                "multiplayer matchmaking is not available in browser builds"
            ),
            Ok(session) => match session {},
        }
    }
}
