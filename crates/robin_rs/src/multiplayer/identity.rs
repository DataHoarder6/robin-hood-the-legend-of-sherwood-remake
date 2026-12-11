//! Persistent transport identity for multiplayer.
//!
//! Every install keeps one root Ed25519 seed on disk. Each transport role
//! derives its own iroh [`SecretKey`] from it with domain separation
//! (`native_game_identity::IdentityRole`): the host endpoint, the joining
//! client, and the leaderboard identity never share a public key.
//! The host endpoint's public half — the [`EndpointId`] — is the address
//! other players use to connect, both directly (`--connect <endpoint-id>`)
//! and through matchmaking (the hosted game advertises this id as its
//! `connect_addr`).
//!
//! Keeping the key persistent means the endpoint id is known *before*
//! the game endpoint is actually bound: matchmaking can advertise the
//! host's id at create-game time, and the real endpoint only comes up
//! when the mission launches.  Joining peers resolve the id through
//! iroh's relay + DNS address lookup, so no bind address, port, or NAT
//! configuration is ever exchanged.

use super::MultiplayerError;
#[cfg(not(target_arch = "wasm32"))]
use crate::native_game_identity::{IdentityRole, role_seed};
use ed25519_dalek::Signer as _;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, endpoint::presets};
#[cfg(not(target_arch = "wasm32"))]
use iroh::{RelayMode, RelayUrl};
use robin_run_protocol::Signature64;

/// ALPN for game-session connections (`--server` / `--connect`).
pub const GAME_ALPN: &[u8] = b"robinhood/game/0";

/// The per-install host endpoint key (created on first use).
#[cfg(not(target_arch = "wasm32"))]
pub fn game_secret_key() -> Result<SecretKey, MultiplayerError> {
    // The identity store reports its failures as text.
    let seed = role_seed(IdentityRole::HostTransport)
        .map_err(|error| MultiplayerError::Identity(error.into()))?;
    Ok(secret_key_from_seed(seed))
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn secret_key_from_seed(seed: [u8; 32]) -> SecretKey {
    SecretKey::from_bytes(&seed)
}

/// Sign an already domain-separated claim with a game identity key.
///
/// Iroh's secret key wraps the same Ed25519 seed, so the signature verifies
/// with the public key carried by the same key's [`EndpointId`]. This is what
/// lets a peer check an advertised game id without any out-of-band key
/// exchange.
pub fn sign_game_identity_claim(key: &SecretKey, claim: &[u8]) -> Signature64 {
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&key.to_bytes());
    Signature64::from_bytes(signing_key.sign(claim).to_bytes())
}

/// The joining client's durable transport key, derived from the install seed
/// under its own role.
///
/// The host authenticates a native peer by its iroh endpoint id. A client that
/// generated a fresh key per process presented a new owner on restart and was
/// refused as a fresh seat while the roster was full. Both roles derive from
/// the install's one root seed, with a domain tag so one install can host and
/// join without the two endpoints colliding.
#[cfg(not(target_arch = "wasm32"))]
pub fn client_secret_key() -> Result<SecretKey, MultiplayerError> {
    let seed = role_seed(IdentityRole::ClientTransport)
        .map_err(|error| MultiplayerError::Identity(error.into()))?;
    Ok(secret_key_from_seed(seed))
}

/// Browser gameplay uses an ephemeral iroh transport endpoint and the isolated
/// stable-shell signer as its one durable identity. Refuse to manufacture a
/// second durable seed inside game WASM.
#[cfg(target_arch = "wasm32")]
pub fn game_secret_key() -> Result<SecretKey, MultiplayerError> {
    Err(MultiplayerError::Unavailable(
        "browser hosting has no durable iroh key; use the isolated durable identity signer".into(),
    ))
}

/// The endpoint id other players dial to reach games hosted from this
/// install.  Stable across restarts.
pub fn local_endpoint_id_string() -> Result<String, MultiplayerError> {
    Ok(game_secret_key()?.public().to_string())
}

/// Bind an iroh endpoint with the given identity and single ALPN.
///
/// Address lookup is layered: the n0 DNS/pkarr system from the N0
/// preset (fast when its servers are reachable) plus publish/resolve
/// on the BitTorrent Mainline DHT, which works with no hosted
/// infrastructure at all.
pub async fn bind_endpoint(key: SecretKey, alpn: &[u8]) -> Result<Endpoint, MultiplayerError> {
    #[cfg(target_arch = "wasm32")]
    {
        return Endpoint::builder(presets::N0)
            .secret_key(key)
            .alpns(vec![alpn.to_vec()])
            .bind()
            .await
            .map_err(|e| MultiplayerError::transport("bind iroh endpoint", e));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        bind_endpoint_with_relay(key, alpn, None).await
    }
}

/// Bind while optionally retaining the exact relay route of a cross-mission
/// session, so already-redeemed browser peers can reach the replacement
/// transport through the route authenticated by their invitation.
#[cfg(not(target_arch = "wasm32"))]
pub async fn bind_endpoint_with_relay(
    key: SecretKey,
    alpn: &[u8],
    relay_url: Option<RelayUrl>,
) -> Result<Endpoint, MultiplayerError> {
    let mut builder = Endpoint::builder(presets::N0)
        .secret_key(key)
        .alpns(vec![alpn.to_vec()])
        .address_lookup(iroh_mainline_address_lookup::DhtAddressLookup::builder());
    if let Some(relay_url) = relay_url {
        builder = builder.relay_mode(RelayMode::custom([relay_url]));
    }
    builder
        .bind()
        .await
        .map_err(|e| MultiplayerError::transport("bind iroh endpoint", e))
}

/// Bind an endpoint on a fresh throwaway identity (matchmaking swarm
/// membership, joining clients) with the same lookup layering.
pub async fn bind_ephemeral_endpoint() -> Result<Endpoint, MultiplayerError> {
    let builder = Endpoint::builder(presets::N0).secret_key(SecretKey::generate());
    #[cfg(not(target_arch = "wasm32"))]
    let builder = builder.address_lookup(iroh_mainline_address_lookup::DhtAddressLookup::builder());
    builder
        .bind()
        .await
        .map_err(|e| MultiplayerError::transport("bind iroh endpoint", e))
}

/// Parse a connect string into an [`EndpointAddr`].
///
/// Accepts either a bare endpoint id (the normal case — addresses are
/// resolved through relay/DNS lookup) or a JSON-serialized
/// [`EndpointAddr`] carrying explicit transport addresses (used by
/// tests and relay-less setups).
pub fn parse_connect_addr(raw: &str) -> Result<EndpointAddr, MultiplayerError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<EndpointAddr>(trimmed).map_err(|e| {
            MultiplayerError::invalid_address(format!("parse endpoint address `{trimmed}`"), e)
        });
    }
    trimmed
        .parse::<EndpointId>()
        .map(EndpointAddr::from)
        .map_err(|e| MultiplayerError::invalid_address(format!("parse endpoint id `{trimmed}`"), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(not(target_arch = "wasm32"), test)]
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    fn connect_addr_roundtrips_json_and_id() {
        let key = SecretKey::generate();
        let id = key.public();
        let parsed = parse_connect_addr(&id.to_string()).expect("bare id parses");
        assert_eq!(parsed.id, id);

        let addr = EndpointAddr::from(id);
        let json = serde_json::to_string(&addr).expect("addr serializes");
        let parsed = parse_connect_addr(&json).expect("json addr parses");
        assert_eq!(parsed.id, id);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn iroh_key_preserves_the_ed25519_game_identity() {
        let seed = [0x57; 32];
        let key = secret_key_from_seed(seed);
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);

        assert_eq!(key.to_bytes(), signing_key.to_bytes());
        assert_eq!(
            key.public().as_bytes(),
            signing_key.verifying_key().as_bytes()
        );
    }

    #[test]
    #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
    fn no_identity_role_shares_a_public_key_with_another() {
        use crate::native_game_identity::{IdentityRole, derive_role_seed};

        let seed = [0x5A; 32];
        let host = *secret_key_from_seed(derive_role_seed(&seed, IdentityRole::HostTransport))
            .public()
            .as_bytes();
        let client = *secret_key_from_seed(derive_role_seed(&seed, IdentityRole::ClientTransport))
            .public()
            .as_bytes();
        let leaderboard_seed = derive_role_seed(&seed, IdentityRole::Leaderboard);
        let leaderboard = ed25519_dalek::SigningKey::from_bytes(&leaderboard_seed)
            .verifying_key()
            .to_bytes();

        assert_ne!(host, client);
        assert_ne!(host, leaderboard);
        assert_ne!(client, leaderboard);
        for public in [host, client, leaderboard] {
            assert_ne!(public, seed, "a role must not expose the root seed");
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn game_identity_claim_verifies_under_the_advertised_endpoint_id() {
        let key = secret_key_from_seed([0x11; 32]);
        let claim = b"domain separated matchmaking claim";
        let signature = sign_game_identity_claim(&key, claim);
        let endpoint = key.public();
        let public = robin_run_protocol::PublicKey32::from_bytes(*endpoint.as_bytes());
        assert!(
            robin_run_protocol::authentication::verify_ed25519_strict_typed(
                &public, &signature, claim,
            )
            .is_ok()
        );
        assert!(
            robin_run_protocol::authentication::verify_ed25519_strict_typed(
                &public,
                &signature,
                b"other claim",
            )
            .is_err()
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn browser_refuses_a_second_durable_transport_identity() {
        let error = game_secret_key().expect_err("browser must use the isolated durable signer");
        assert!(
            error
                .to_string()
                .contains("isolated durable identity signer")
        );
        assert_eq!(
            local_endpoint_id_string().unwrap_err().to_string(),
            error.to_string()
        );
    }
}
