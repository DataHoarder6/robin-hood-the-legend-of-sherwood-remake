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
//! Joiners sign each Join/Leave with the ephemeral secret key of their
//! matchmaking gossip endpoint, and the claimed `peer_id` *is* that key's
//! public endpoint id, so the host verifies the signature against the
//! claimed peer_id before the message may touch the roster: a peer cannot
//! take or vacate another peer's seat. Legacy stance (mirroring unsigned
//! Announce/Start on this tree): unsigned Join/Leave are hard-rejected by
//! the verified decode path — the roster is only ever changed by verified
//! messages. The serde shape keeps an optional signature with a default
//! solely so pre-signing payloads still decode as plain JSON (and new
//! signed payloads still decode on old peers, which ignore the unknown
//! field); decoding is not acceptance.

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
    // Display strings are bounded by the distributed-mod offer's existing
    // text limit rather than a new invented one; a signed listing whose
    // offer fails the offer's own validation is not a lobby either. The
    // endpoint-id shape itself is enforced by signature verification
    // (`verify_announcement` parses `game.id`), not here — this predicate
    // is also applied to locally constructed listings whose ids are not
    // endpoint ids.
    const TEXT_LIMIT: usize = robin_engine::multiplayer::DistributedModOffer::TEXT_BYTE_LIMIT;
    game.coop.validate().is_ok()
        && (1..=crate::multiplayer::MAX_MULTIPLAYER_PLAYERS).contains(&game.players)
        && game.max_players <= crate::multiplayer::MAX_MULTIPLAYER_PLAYERS
        && game.mission_name.len() <= TEXT_LIMIT
        && game.host.len() <= TEXT_LIMIT
        && game.state.len() <= TEXT_LIMIT
        && game
            .host_content
            .as_ref()
            .is_none_or(|offer| offer.validate().is_ok())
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
        /// Signature by the ephemeral gossip key named by `peer_id`.
        /// Optional only so legacy payloads still decode as JSON; the
        /// verified decode path rejects unsigned Joins (see
        /// `decode_verified_topic_msg`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<Signature64>,
    },
    /// Joiner: I backed out.
    Leave {
        game_id: String,
        nickname: String,
        #[serde(default)]
        peer_id: String,
        /// Signature by the ephemeral gossip key named by `peer_id`
        /// (same legacy-decode rationale as `Join::signature`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<Signature64>,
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
// start signal (or vice versa), and a Join signature from being replayed as
// a Leave. All end in the NUL `domain_separated_bytes` requires, and all
// bind the network protocol so a signature from a client on another
// protocol cannot be replayed into this version's lobby.
#[cfg(not(target_arch = "wasm32"))]
const ANNOUNCEMENT_DOMAIN: &[u8] = b"robinhood/matchmaking/announcement/v1\0";
#[cfg(not(target_arch = "wasm32"))]
const START_DOMAIN: &[u8] = b"robinhood/matchmaking/start/v1\0";
#[cfg(not(target_arch = "wasm32"))]
const JOIN_DOMAIN: &[u8] = b"robinhood/matchmaking/join/v1\0";
#[cfg(not(target_arch = "wasm32"))]
const LEAVE_DOMAIN: &[u8] = b"robinhood/matchmaking/leave/v1\0";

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

/// The join/seat claim a joiner signs. `peer_id` is inside the signed bytes
/// so the signature binds the claimed identity, not just the game.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Serialize)]
struct JoinClaim<'a> {
    net_protocol: u32,
    game_id: &'a str,
    nickname: &'a str,
    peer_id: &'a str,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Serialize)]
struct LeaveClaim<'a> {
    net_protocol: u32,
    game_id: &'a str,
    nickname: &'a str,
    peer_id: &'a str,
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

#[cfg(not(target_arch = "wasm32"))]
fn join_bytes(game_id: &str, nickname: &str, peer_id: &str) -> Result<Vec<u8>, CanonicalError> {
    domain_separated_bytes(
        JOIN_DOMAIN,
        &JoinClaim {
            net_protocol: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            game_id,
            nickname,
            peer_id,
        },
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn leave_bytes(game_id: &str, nickname: &str, peer_id: &str) -> Result<Vec<u8>, CanonicalError> {
    domain_separated_bytes(
        LEAVE_DOMAIN,
        &LeaveClaim {
            net_protocol: robin_engine::multiplayer::NET_PROTOCOL_VERSION,
            game_id,
            nickname,
            peer_id,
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

/// Sign a Join/Leave claim with a supplied key. Production passes the
/// worker's ephemeral gossip endpoint key — the key whose public half is
/// the claimed `peer_id`; tests pass generated keys to model other peers.
#[cfg(not(target_arch = "wasm32"))]
fn sign_join_with(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    key: &iroh::SecretKey,
) -> Result<Signature64, CanonicalError> {
    Ok(super::identity::sign_game_identity_claim(
        key,
        &join_bytes(game_id, nickname, peer_id)?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn sign_leave_with(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    key: &iroh::SecretKey,
) -> Result<Signature64, CanonicalError> {
    Ok(super::identity::sign_game_identity_claim(
        key,
        &leave_bytes(game_id, nickname, peer_id)?,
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

/// Build a signed Join with the sender's ephemeral gossip key. The worker
/// passes its endpoint secret, whose public half is `peer_id`; a key that
/// cannot sign is an error and no unsigned Join is ever sent instead.
#[cfg(not(target_arch = "wasm32"))]
fn signed_join(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    key: &iroh::SecretKey,
) -> Result<TopicMsg, String> {
    let signature = sign_join_with(game_id, nickname, peer_id, key)
        .map_err(|error| format!("canonical join bytes: {error}"))?;
    Ok(TopicMsg::Join {
        game_id: game_id.to_owned(),
        nickname: nickname.to_owned(),
        peer_id: peer_id.to_owned(),
        signature: Some(signature),
    })
}

/// Build a signed Leave; see [`signed_join`].
#[cfg(not(target_arch = "wasm32"))]
fn signed_leave(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    key: &iroh::SecretKey,
) -> Result<TopicMsg, String> {
    let signature = sign_leave_with(game_id, nickname, peer_id, key)
        .map_err(|error| format!("canonical leave bytes: {error}"))?;
    Ok(TopicMsg::Leave {
        game_id: game_id.to_owned(),
        nickname: nickname.to_owned(),
        peer_id: peer_id.to_owned(),
        signature: Some(signature),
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

/// The claimed peer_id *is* the signer's public key, in the canonical
/// form an honest sender emits (`EndpointId::to_string()` of its gossip
/// endpoint). A peer_id that parses but is not canonical (different
/// casing/spelling of the same key) is rejected rather than normalized,
/// so the claimed string and the verifying key cannot drift apart.
#[cfg(not(target_arch = "wasm32"))]
fn peer_public_key(peer_id: &str) -> Result<PublicKey32, String> {
    let endpoint = peer_id
        .parse::<EndpointId>()
        .map_err(|error| format!("invalid peer endpoint id `{peer_id}`: {error}"))?;
    if endpoint.to_string() != peer_id {
        return Err(format!(
            "peer endpoint id `{peer_id}` is not in canonical form"
        ));
    }
    Ok(PublicKey32::from_bytes(*endpoint.as_bytes()))
}

/// Verify a Join: the signature must be valid under the key named by the
/// claimed `peer_id` (signer == claimed peer), over a claim binding the
/// game, nickname and peer_id. A signature by any other key — including
/// one claiming a victim's peer_id — fails here.
#[cfg(not(target_arch = "wasm32"))]
fn verify_join(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    signature: &Signature64,
) -> Result<(), String> {
    let key = peer_public_key(peer_id)?;
    let claim = join_bytes(game_id, nickname, peer_id)
        .map_err(|error| format!("canonical join bytes: {error}"))?;
    verify_ed25519_strict_typed(&key, signature, &claim)
        .map_err(|error| format!("join signature for `{peer_id}`: {error}"))
}

/// Verify a Leave; see [`verify_join`].
#[cfg(not(target_arch = "wasm32"))]
fn verify_leave(
    game_id: &str,
    nickname: &str,
    peer_id: &str,
    signature: &Signature64,
) -> Result<(), String> {
    let key = peer_public_key(peer_id)?;
    let claim = leave_bytes(game_id, nickname, peer_id)
        .map_err(|error| format!("canonical leave bytes: {error}"))?;
    verify_ed25519_strict_typed(&key, signature, &claim)
        .map_err(|error| format!("leave signature for `{peer_id}`: {error}"))
}

/// Decode a gossip payload and authenticate every signed message before any
/// of it can enter the worker's soft state. Unsigned, altered and
/// wrong-key messages are refused here, not merely hidden in the UI.
///
/// Join/Leave mirror the Announce/Start precedent on this tree: unsigned
/// messages are hard-rejected (the `Option` signature exists only so a
/// legacy payload still decodes as plain JSON and fails here with a clear
/// "unsigned" error, instead of an opaque missing-field error). The
/// worker roster helpers re-verify independently, so only a verified
/// Join/Leave can ever change the roster.
#[cfg(not(target_arch = "wasm32"))]
fn decode_verified_topic_msg(bytes: &[u8]) -> Result<TopicMsg, String> {
    let message: TopicMsg = serde_json::from_slice(bytes)
        .map_err(|error| format!("decode matchmaking message: {error}"))?;
    match &message {
        TopicMsg::Announce { game, signature } => verify_announcement(game, signature)?,
        TopicMsg::Start { game, signature } => verify_start(game, signature)?,
        TopicMsg::Join {
            game_id,
            nickname,
            peer_id,
            signature,
        } => {
            let signature = signature
                .as_ref()
                .ok_or_else(|| "unsigned join (legacy) refused".to_owned())?;
            verify_join(game_id, nickname, peer_id, signature)?;
        }
        TopicMsg::Leave {
            game_id,
            nickname,
            peer_id,
            signature,
        } => {
            let signature = signature
                .as_ref()
                .ok_or_else(|| "unsigned leave (legacy) refused".to_owned())?;
            verify_leave(game_id, nickname, peer_id, signature)?;
        }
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

    /// Maximum distinct advertised games retained in the listings table.
    ///
    /// Hosts re-announce every `BROADCAST_INTERVAL` (2s) and an entry lives
    /// for `SOFT_STATE_TTL` (60s), so one live host refreshes its entry
    /// ~30 times per TTL window and a healthy swarm is bounded by the
    /// rendezvous bootstrap fan-out (at most 64 candidate ids per round,
    /// see `should_rebootstrap`). 256 entries is four times that fan-out:
    /// far above any plausible count of simultaneously advertised games,
    /// while capping the table — and the whole-table clone+sort snapshot
    /// sent on every dirty tick — at 256 gossip payloads instead of
    /// letting a flood of distinct signers grow it without bound. Each
    /// entry costs one gossip payload, so the table's memory is bounded
    /// by the cap times the maximum gossip payload size.
    pub(crate) const MAX_LISTINGS: usize = 256;

    /// Insert or refresh a listing, evicting to keep the table at
    /// [`MAX_LISTINGS`] entries. Refreshing an existing id never evicts.
    /// Eviction is deterministic and independent of `HashMap` iteration
    /// order: expired entries (age ≥ `SOFT_STATE_TTL` at `now`) go first,
    /// oldest-seen first; otherwise the oldest-seen entry goes. Ties on
    /// seen-at break toward the lexicographically smallest game id. A
    /// linear scan is fine at this cap and keeps the policy auditable.
    pub(crate) fn insert_listing(
        listings: &mut HashMap<String, (GameListing, Instant)>,
        game: GameListing,
        now: Instant,
    ) {
        let id = game.id.clone();
        if let Some(existing) = listings.get_mut(&id) {
            *existing = (game, now);
            return;
        }
        while listings.len() >= MAX_LISTINGS {
            let expired_victim = listings
                .iter()
                .filter(|(_, (_, seen))| now.saturating_duration_since(*seen) >= SOFT_STATE_TTL)
                .min_by(|a, b| a.1.1.cmp(&b.1.1).then_with(|| a.0.cmp(b.0)))
                .map(|(existing_id, _)| existing_id.clone());
            let victim = expired_victim.or_else(|| {
                listings
                    .iter()
                    .min_by(|a, b| a.1.1.cmp(&b.1.1).then_with(|| a.0.cmp(b.0)))
                    .map(|(existing_id, _)| existing_id.clone())
            });
            match victim {
                Some(victim_id) => {
                    listings.remove(&victim_id);
                }
                None => break,
            }
        }
        listings.insert(id, (game, now));
    }

    /// Drop joiners whose last verified Join is older than the soft-state
    /// TTL, so a departed joiner cannot be baked into the Start roster.
    pub(crate) fn prune_expired_joiners(joiners: &mut HashMap<String, Instant>, now: Instant) {
        joiners.retain(|_, seen| now.saturating_duration_since(*seen) < SOFT_STATE_TTL);
    }

    /// The authoritative player count a host may bake into Start from its
    /// verified joiner roster: host plus joiners, must land in
    /// `1..=MAX_MULTIPLAYER_PLAYERS`. Anything else is an inconsistent
    /// roster (a bug, or state a future change smuggled in) and is refused
    /// rather than clamped into a session nobody agreed to.
    pub(crate) fn host_expected_players(joiner_count: usize) -> Result<u32, String> {
        let joiners = u32::try_from(joiner_count).map_err(|_| {
            format!(
                "verified joiner count {joiner_count} exceeds the maximum player count {}",
                crate::multiplayer::MAX_MULTIPLAYER_PLAYERS
            )
        })?;
        let expected = joiners.checked_add(1).ok_or_else(|| {
            format!("verified joiner count {joiner_count} overflows the host player count")
        })?;
        if !(1..=crate::multiplayer::MAX_MULTIPLAYER_PLAYERS).contains(&expected) {
            return Err(format!(
                "host roster of 1 + {joiner_count} verified joiners = {expected} players is outside 1..={}",
                crate::multiplayer::MAX_MULTIPLAYER_PLAYERS
            ));
        }
        Ok(expected)
    }

    /// Apply a Join to the host roster only if it verifies. `Ok(true)` =
    /// roster changed, `Ok(false)` = verified but not applicable (other
    /// game, own peer, lobby full), `Err` = refused (unsigned or a
    /// signature that does not verify under the claimed peer_id). The
    /// roster key is the verified peer_id itself — never the nickname,
    /// never a caller-claimed string standing in for an identity.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_verified_join(
        joiners: &mut HashMap<String, Instant>,
        local_peer_id: &str,
        hosted_game_id: &str,
        game_id: &str,
        nickname: &str,
        peer_id: &str,
        signature: Option<&Signature64>,
        now: Instant,
    ) -> Result<bool, String> {
        let signature = signature.ok_or_else(|| {
            "unsigned join (legacy) refused: only a verified join may take a seat".to_owned()
        })?;
        verify_join(game_id, nickname, peer_id, signature)?;
        if hosted_game_id != game_id || peer_id == local_peer_id {
            return Ok(false);
        }
        let max_joiners = (crate::multiplayer::MAX_MULTIPLAYER_PLAYERS as usize).saturating_sub(1);
        if !joiners.contains_key(peer_id) && joiners.len() >= max_joiners {
            return Ok(false);
        }
        joiners.insert(peer_id.to_owned(), now);
        Ok(true)
    }

    /// Apply a Leave to the host roster only if it verifies under the
    /// claimed peer_id; see [`apply_verified_join`] for the contract.
    /// Only the holder of the peer's ephemeral key can vacate its seat.
    pub(crate) fn apply_verified_leave(
        joiners: &mut HashMap<String, Instant>,
        hosted_game_id: &str,
        game_id: &str,
        nickname: &str,
        peer_id: &str,
        signature: Option<&Signature64>,
    ) -> Result<bool, String> {
        let signature = signature.ok_or_else(|| {
            "unsigned leave (legacy) refused: only a verified leave may vacate a seat".to_owned()
        })?;
        verify_leave(game_id, nickname, peer_id, signature)?;
        if hosted_game_id != game_id {
            return Ok(false);
        }
        Ok(joiners.remove(peer_id).is_some())
    }

    /// The local player's current involvement.
    enum Role {
        Browsing,
        Hosting {
            game: GameListing,
            /// Verified joiner peer_id → last time their signed Join was seen.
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
        /// Secret half of the ephemeral gossip endpoint key named by
        /// `local_peer_id`; signs every Join/Leave this worker sends.
        /// (`from_bytes(to_bytes())` copies the endpoint's key — the
        /// endpoint itself stays owned by `run_worker` for shutdown.)
        local_secret_key: iroh::SecretKey,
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
        // The ephemeral endpoint key *is* the Join/Leave signing identity:
        // its public half is `local_peer_id`, exactly what peers verify
        // the signature against.
        let local_secret_key = iroh::SecretKey::from_bytes(&endpoint.secret_key().to_bytes());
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
            local_secret_key,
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
            match signed_leave(
                game_id,
                &worker.nickname,
                &worker.local_peer_id,
                &worker.local_secret_key,
            ) {
                Ok(message) => worker.broadcast(&message).await,
                Err(error) => {
                    tracing::error!("sign matchmaking leave on shutdown: {error}");
                }
            }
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

        /// Sign and broadcast a Join with the ephemeral gossip key. A key
        /// that cannot sign is reported instead of silently emitting an
        /// unsigned Join no host will count.
        async fn broadcast_join(&self, game_id: &str) {
            match signed_join(
                game_id,
                &self.nickname,
                &self.local_peer_id,
                &self.local_secret_key,
            ) {
                Ok(message) => self.broadcast(&message).await,
                Err(error) => {
                    tracing::error!("sign matchmaking join: {error}");
                    let _ = self.events.send(MatchmakingEvent::Error(error));
                }
            }
        }

        /// Sign and broadcast a Leave; see [`Self::broadcast_join`].
        async fn broadcast_leave(&self, game_id: &str) {
            match signed_leave(
                game_id,
                &self.nickname,
                &self.local_peer_id,
                &self.local_secret_key,
            ) {
                Ok(message) => self.broadcast(&message).await,
                Err(error) => {
                    tracing::error!("sign matchmaking leave: {error}");
                    let _ = self.events.send(MatchmakingEvent::Error(error));
                }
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
                    insert_listing(&mut self.listings, game.clone(), Instant::now());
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
                    signature,
                } => {
                    // The gossip sender is not trusted as an identity:
                    // only a Join whose signature verifies under the
                    // claimed peer_id may touch the roster (the verified
                    // decode path already refused forgeries; re-verifying
                    // here keeps the roster safe for any caller). The
                    // nickname is display data inside the signed claim,
                    // never a roster key.
                    if let Role::Hosting { game, joiners, .. } = &mut self.role {
                        let hosted_game_id = game.id.clone();
                        let local_peer_id = self.local_peer_id.clone();
                        match apply_verified_join(
                            joiners,
                            &local_peer_id,
                            &hosted_game_id,
                            &game_id,
                            &nickname,
                            &peer_id,
                            signature.as_ref(),
                            Instant::now(),
                        ) {
                            Ok(true) => {
                                game.players = 1 + joiners.len() as u32;
                                let _ = self
                                    .events
                                    .send(MatchmakingEvent::GameUpdated(game.clone()));
                            }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(
                                    "rejected unverified matchmaking join for `{game_id}`: \
                                     {error}"
                                );
                            }
                        }
                    }
                }
                TopicMsg::Leave {
                    game_id,
                    nickname,
                    peer_id,
                    signature,
                } => {
                    if let Role::Hosting { game, joiners, .. } = &mut self.role {
                        let hosted_game_id = game.id.clone();
                        match apply_verified_leave(
                            joiners,
                            &hosted_game_id,
                            &game_id,
                            &nickname,
                            &peer_id,
                            signature.as_ref(),
                        ) {
                            Ok(_) => {}
                            Err(error) => {
                                tracing::warn!(
                                    "rejected unverified matchmaking leave for `{game_id}`: \
                                     {error}"
                                );
                            }
                        }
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
                    self.broadcast_join(&game_id).await;
                    self.last_broadcast = Instant::now();
                    let _ = self.events.send(MatchmakingEvent::Joined(joined));
                }
                Command::Leave => {
                    if let Role::Joined { game_id } = &self.role {
                        let game_id = game_id.clone();
                        self.broadcast_leave(&game_id).await;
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
                        // Roster safety net, independent of how the
                        // joiners map was populated: drop ghosts whose
                        // verified Join is past the TTL, then refuse to
                        // bake a count outside 1..=max into the
                        // authoritative Start instead of clamping it
                        // into a session peers never agreed to.
                        prune_expired_joiners(joiners, Instant::now());
                        let expected_players = match host_expected_players(joiners.len()) {
                            Ok(expected) => expected,
                            Err(error) => {
                                tracing::warn!(
                                    "refusing to start matchmaking game with an \
                                     inconsistent verified roster: {error}"
                                );
                                let _ = self.events.send(MatchmakingEvent::Error(error));
                                return true;
                            }
                        };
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
                            players: expected_players as u8,
                            ..game.coop
                        };
                        if let Err(error) = coop.validate() {
                            let _ = self.events.send(MatchmakingEvent::Error(error));
                            return true;
                        }
                        game.coop = coop;
                        game.state = "started".to_string();
                        game.start_at_epoch_ms = Some(start_at_epoch_ms);
                        game.players = expected_players;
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
                        prune_expired_joiners(joiners, now);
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
                        match signed_join(
                            game_id,
                            &self.nickname,
                            &self.local_peer_id,
                            &self.local_secret_key,
                        ) {
                            Ok(message) => outgoing.push(message),
                            Err(error) => {
                                tracing::error!("sign matchmaking join: {error}");
                                let _ = self.events.send(MatchmakingEvent::Error(error));
                            }
                        }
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
            signature: None,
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
            signature: None,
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

    fn distinct_signing_key(index: usize) -> iroh::SecretKey {
        let mut seed = [0xA5u8; 32];
        seed[..8].copy_from_slice(&(index as u64).to_le_bytes());
        iroh::SecretKey::from_bytes(&seed)
    }

    #[test]
    fn forged_join_with_victim_peer_id_does_not_increment_roster() {
        use super::native::apply_verified_join;
        use std::collections::HashMap;
        use std::time::Instant;

        let host = signing_key(0x11);
        let victim = signing_key(0x22);
        let attacker = signing_key(0x33);
        let hosted_game_id = "game".to_string();
        let local_peer_id = host.public().to_string();
        let victim_peer_id = victim.public().to_string();
        let now = Instant::now();
        let mut joiners: HashMap<String, Instant> = HashMap::new();

        // The victim's own signed Join takes a seat.
        let victim_signature =
            super::sign_join_with("game", "Victim", &victim_peer_id, &victim).expect("sign join");
        assert!(
            apply_verified_join(
                &mut joiners,
                &local_peer_id,
                &hosted_game_id,
                "game",
                "Victim",
                &victim_peer_id,
                Some(&victim_signature),
                now,
            )
            .expect("honest join applies")
        );
        assert_eq!(joiners.len(), 1);

        // The attacker signs with its own key but claims the victim's
        // peer_id: verification against the claimed key must fail and the
        // roster must not change.
        let forged_signature = super::sign_join_with("game", "Victim", &victim_peer_id, &attacker)
            .expect("sign forged join");
        assert!(
            apply_verified_join(
                &mut joiners,
                &local_peer_id,
                &hosted_game_id,
                "game",
                "Victim",
                &victim_peer_id,
                Some(&forged_signature),
                now,
            )
            .is_err(),
            "forged join claiming the victim peer_id was accepted"
        );
        assert_eq!(joiners.len(), 1);
        assert!(joiners.contains_key(&victim_peer_id));

        // The verified gossip decode path refuses the forged broadcast too.
        let forged = TopicMsg::Join {
            game_id: "game".into(),
            nickname: "Victim".into(),
            peer_id: victim_peer_id.clone(),
            signature: Some(forged_signature),
        };
        let bytes = encode_topic_broadcast(&forged).expect("encode");
        assert!(
            verified_decode(&bytes).is_err(),
            "forged join broadcast passed verified decode"
        );
    }

    #[test]
    fn forged_leave_with_victim_peer_id_does_not_decrement() {
        use super::native::{apply_verified_join, apply_verified_leave};
        use std::collections::HashMap;
        use std::time::Instant;

        let host = signing_key(0x11);
        let victim = signing_key(0x22);
        let attacker = signing_key(0x33);
        let hosted_game_id = "game".to_string();
        let local_peer_id = host.public().to_string();
        let victim_peer_id = victim.public().to_string();
        let now = Instant::now();
        let mut joiners: HashMap<String, Instant> = HashMap::new();

        let join_signature =
            super::sign_join_with("game", "Victim", &victim_peer_id, &victim).expect("sign join");
        assert!(
            apply_verified_join(
                &mut joiners,
                &local_peer_id,
                &hosted_game_id,
                "game",
                "Victim",
                &victim_peer_id,
                Some(&join_signature),
                now,
            )
            .expect("honest join applies")
        );
        assert_eq!(joiners.len(), 1);

        // The attacker signs a Leave with its own key while claiming the
        // victim's peer_id; the victim must remain on the roster.
        let forged_signature = super::sign_leave_with("game", "Victim", &victim_peer_id, &attacker)
            .expect("sign forged leave");
        assert!(
            apply_verified_leave(
                &mut joiners,
                &hosted_game_id,
                "game",
                "Victim",
                &victim_peer_id,
                Some(&forged_signature),
            )
            .is_err(),
            "forged leave claiming the victim peer_id was accepted"
        );
        assert_eq!(joiners.len(), 1);
        assert!(joiners.contains_key(&victim_peer_id));

        // The victim's own signed Leave removes exactly that seat.
        let leave_signature =
            super::sign_leave_with("game", "Victim", &victim_peer_id, &victim).expect("sign leave");
        assert!(
            apply_verified_leave(
                &mut joiners,
                &hosted_game_id,
                "game",
                "Victim",
                &victim_peer_id,
                Some(&leave_signature),
            )
            .expect("honest leave applies")
        );
        assert!(joiners.is_empty());
    }

    #[test]
    fn signed_join_leave_roundtrip_verifies() {
        let joiner = signing_key(0x44);
        let peer_id = joiner.public().to_string();
        let join_signature =
            super::sign_join_with("game", "Player", &peer_id, &joiner).expect("sign join");
        let leave_signature =
            super::sign_leave_with("game", "Player", &peer_id, &joiner).expect("sign leave");

        let join = TopicMsg::Join {
            game_id: "game".into(),
            nickname: "Player".into(),
            peer_id: peer_id.clone(),
            signature: Some(join_signature),
        };
        let bytes = encode_topic_broadcast(&join).expect("encode");
        match verified_decode(&bytes).expect("honest signed join passes verification") {
            TopicMsg::Join { signature, .. } => {
                assert_eq!(signature, Some(join_signature));
            }
            other => panic!("wrong variant {other:?}"),
        }
        assert!(
            super::verify_join("game", "Player", &peer_id, &join_signature).is_ok(),
            "honest join signature did not verify"
        );

        let leave = TopicMsg::Leave {
            game_id: "game".into(),
            nickname: "Player".into(),
            peer_id: peer_id.clone(),
            signature: Some(leave_signature),
        };
        let bytes = encode_topic_broadcast(&leave).expect("encode");
        assert!(
            verified_decode(&bytes).is_ok(),
            "honest signed leave was rejected"
        );

        // Altering a signed field, or reusing the Join signature in the
        // Leave domain, must fail.
        assert!(
            super::verify_join("game", "Mallory", &peer_id, &join_signature).is_err(),
            "join signature verified for a different nickname"
        );
        assert!(
            super::verify_leave("game", "Player", &peer_id, &join_signature).is_err(),
            "join signature verified in the leave domain"
        );
    }

    #[test]
    fn legacy_unsigned_join_does_not_count() {
        use super::native::{apply_verified_join, apply_verified_leave};
        use std::collections::HashMap;
        use std::time::Instant;

        let victim = signing_key(0x22);
        let victim_peer_id = victim.public().to_string();
        let now = Instant::now();
        let mut joiners: HashMap<String, Instant> = HashMap::from([(victim_peer_id.clone(), now)]);

        // A pre-signing peer's payload omits the signature field entirely
        // (skip_serializing_if) and still decodes as plain JSON — the
        // legacy wire shape is preserved at the serde layer.
        let legacy_join = TopicMsg::Join {
            game_id: "game".into(),
            nickname: "Victim".into(),
            peer_id: victim_peer_id.clone(),
            signature: None,
        };
        let legacy_bytes = serde_json::to_vec(&legacy_join).expect("encode legacy");
        let decoded: TopicMsg =
            serde_json::from_slice(&legacy_bytes).expect("legacy join still decodes as JSON");
        assert!(matches!(
            decoded,
            TopicMsg::Join {
                signature: None,
                ..
            }
        ));

        // Compat stance (mirrors unsigned Announce/Start on this tree):
        // the verified decode path hard-rejects unsigned messages, and
        // the roster helpers refuse them independently — a legacy
        // unsigned Join can never take a seat.
        assert!(
            verified_decode(&legacy_bytes).is_err(),
            "unsigned legacy join passed verified decode"
        );
        assert!(
            apply_verified_join(
                &mut joiners,
                "host-peer",
                "game",
                "game",
                "Victim",
                &victim_peer_id,
                None,
                now,
            )
            .is_err(),
            "unsigned legacy join affected the roster"
        );
        assert_eq!(joiners.len(), 1);

        assert!(
            apply_verified_leave(
                &mut joiners,
                "game",
                "game",
                "Victim",
                &victim_peer_id,
                None
            )
            .is_err(),
            "unsigned legacy leave affected the roster"
        );
        assert_eq!(joiners.len(), 1);
        assert!(joiners.contains_key(&victim_peer_id));
    }

    #[test]
    fn listings_table_stays_at_cap_under_flood() {
        use super::native::{MAX_LISTINGS, insert_listing};
        use std::collections::HashMap;
        use std::time::Duration;
        use std::time::Instant;

        // cap+1 distinct, validly-signed listings: the table must stay
        // at the cap and evict the oldest-seen entry.
        let mut listings: HashMap<String, (GameListing, Instant)> = HashMap::new();
        let base = Instant::now();
        let mut ids = Vec::new();
        for index in 0..=MAX_LISTINGS {
            let key = distinct_signing_key(index);
            let game = listing_advertising(&key);
            ids.push(game.id.clone());
            let bytes = encode_topic_broadcast(&TopicMsg::Announce {
                game: game.clone(),
                signature: sign_listing(&game, &key),
            })
            .expect("encode announcement");
            match verified_decode(&bytes).expect("honest announcement verifies") {
                TopicMsg::Announce { game, .. } => {
                    insert_listing(
                        &mut listings,
                        game,
                        base + Duration::from_millis(index as u64),
                    );
                }
                other => panic!("wrong variant {other:?}"),
            }
        }
        assert_eq!(
            listings.len(),
            MAX_LISTINGS,
            "listings table grew past its cap under flood"
        );
        assert!(
            !listings.contains_key(&ids[0]),
            "oldest listing was not the eviction victim"
        );
        assert!(listings.contains_key(&ids[1]));
        assert!(listings.contains_key(ids.last().expect("last id")));

        // Expired entries are evicted before fresh ones, even when the
        // expired entry is not the insertion being refreshed.
        let mut listings: HashMap<String, (GameListing, Instant)> = HashMap::new();
        let mut ids = Vec::new();
        for index in 0..MAX_LISTINGS {
            let key = distinct_signing_key(1_000 + index);
            let game = listing_advertising(&key);
            ids.push(game.id.clone());
            let seen_at = if index == 0 {
                base
            } else {
                base + Duration::from_secs(50)
            };
            insert_listing(&mut listings, game, seen_at);
        }
        assert_eq!(listings.len(), MAX_LISTINGS);
        let fresh_key = distinct_signing_key(2_000);
        let fresh = listing_advertising(&fresh_key);
        let fresh_id = fresh.id.clone();
        insert_listing(&mut listings, fresh, base + Duration::from_secs(61));
        assert_eq!(listings.len(), MAX_LISTINGS);
        assert!(
            !listings.contains_key(&ids[0]),
            "expired listing was evicted after a fresh one"
        );
        assert!(listings.contains_key(&ids[1]));
        assert!(listings.contains_key(&fresh_id));
    }

    #[test]
    fn expired_joiners_do_not_count_at_start() {
        use super::native::{host_expected_players, prune_expired_joiners};
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        let base = Instant::now();
        let mut joiners: HashMap<String, Instant> = HashMap::from([
            ("stale-peer".to_string(), base),
            ("fresh-peer".to_string(), base + Duration::from_secs(50)),
        ]);
        prune_expired_joiners(&mut joiners, base + Duration::from_secs(61));
        assert_eq!(joiners.len(), 1, "stale joiner survived the start prune");
        assert!(joiners.contains_key("fresh-peer"));
        assert_eq!(
            host_expected_players(joiners.len()).expect("roster in range"),
            2,
            "host plus the one fresh verified joiner"
        );

        assert_eq!(host_expected_players(0).expect("solo host"), 1);
        assert_eq!(host_expected_players(4).expect("full lobby"), 5);
        assert!(
            host_expected_players(5).is_err(),
            "host baked a roster above five players"
        );
        assert!(host_expected_players(100).is_err());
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
