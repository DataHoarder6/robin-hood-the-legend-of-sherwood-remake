//! Durable native game-identity seed storage.
//!
//! One 32-byte seed is the install's root identity. No consumer uses it
//! directly: each trust domain derives its own Ed25519 key from it with a
//! frozen domain tag (`IdentityRole`), so a public key from one domain
//! never identifies another. Keeping persistence here, outside the
//! multiplayer feature, prevents feature selection from creating a second
//! player identity.

use fs2::FileExt;
use sha2::{Digest as _, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

const IDENTITY_KEY_FILE: &str = "multiplayer_identity.key";

/// Load the per-install Ed25519 seed, creating it on first use.
pub(crate) fn durable_game_identity_seed() -> Result<[u8; 32], String> {
    load_or_create_seed_at(&identity_key_path()?)
}

/// One independently derived Ed25519 key per trust domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IdentityRole {
    /// The iroh host endpoint. It is also the browser join-ticket signer and
    /// the matchmaking announcement/start signer: the advertised endpoint id
    /// *is* the verification key, so these are one role, not three.
    #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
    HostTransport,
    /// The joining client's iroh endpoint, which reclaims its seat after a
    /// restart.
    #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
    ClientTransport,
    /// The player's leaderboard identity: username, submissions, owner status.
    Leaderboard,
}

impl IdentityRole {
    /// Frozen for the life of the key. Changing a tag silently rotates the
    /// identity it names, so the golden-vector test pins every one. None is a
    /// prefix of another, and the seed is always the final 32 bytes.
    const fn domain(self) -> &'static [u8] {
        match self {
            #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
            Self::HostTransport => b"robinhood/host-transport/v1",
            #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
            Self::ClientTransport => b"robinhood/joining-client-transport/v1",
            Self::Leaderboard => b"robinhood/leaderboard-identity/v1",
        }
    }
}

/// The 32-byte seed for `role`, read from (or creating) the install seed file.
pub(crate) fn role_seed(role: IdentityRole) -> Result<[u8; 32], String> {
    Ok(derive_role_seed(&durable_game_identity_seed()?, role))
}

/// `SHA-256(domain || seed)`.
pub(crate) fn derive_role_seed(seed: &[u8; 32], role: IdentityRole) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(role.domain());
    hasher.update(seed);
    hasher.finalize().into()
}

fn identity_key_path() -> Result<PathBuf, String> {
    crate::install_home::identity_key_path().ok_or_else(|| {
        format!(
            "no install directory available to store the game identity key `{IDENTITY_KEY_FILE}`"
        )
    })
}

fn load_or_create_seed_at(path: &Path) -> Result<[u8; 32], String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("game identity path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;

    // Native startup paths can request the identity concurrently (for example,
    // leaderboard initialization and multiplayer hosting). Serialize first-use
    // creation so both receive the exact same durable seed.
    let lock_path = parent.join(format!("{IDENTITY_KEY_FILE}.lock"));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| format!("open game identity lock {}: {error}", lock_path.display()))?;
    lock.lock_exclusive()
        .map_err(|error| format!("lock game identity {}: {error}", lock_path.display()))?;

    match read_seed(path) {
        Ok(seed) => Ok(seed),
        Err(ReadSeedError::NotFound) => {
            // Identity creation is outside simulation and requires fresh cryptographic entropy.
            #[allow(clippy::disallowed_methods)]
            let seed = rand::random::<[u8; 32]>();
            write_new_seed(path, &seed)?;
            tracing::info!(path = %path.display(), "generated new durable game identity key");
            Ok(seed)
        }
        Err(ReadSeedError::Invalid(message)) => Err(message),
    }
}

enum ReadSeedError {
    NotFound,
    Invalid(String),
}

fn read_seed(path: &Path) -> Result<[u8; 32], ReadSeedError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReadSeedError::NotFound);
        }
        Err(error) => {
            return Err(ReadSeedError::Invalid(format!(
                "read game identity key {}: {error}",
                path.display()
            )));
        }
    };
    let encoded = contents.trim();
    if encoded.len() != 64 {
        return Err(ReadSeedError::Invalid(format!(
            "corrupt game identity key {}: expected 64 hexadecimal characters, found {}",
            path.display(),
            encoded.len()
        )));
    }
    let mut seed = [0; 32];
    hex::decode_to_slice(encoded, &mut seed).map_err(|error| {
        ReadSeedError::Invalid(format!(
            "corrupt game identity key {}: {error}",
            path.display()
        ))
    })?;
    Ok(seed)
}

fn write_new_seed(path: &Path, seed: &[u8; 32]) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("create game identity key {}: {error}", path.display()))?;
    let encoded = hex::encode(seed);
    if let Err(error) = file
        .write_all(encoded.as_bytes())
        .and_then(|()| file.sync_all())
    {
        // This process created the path while holding the identity lock. A
        // partial private key is unusable and must not shadow a later retry.
        let _ = std::fs::remove_file(path);
        return Err(format!(
            "write game identity key {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_is_created_once_and_reloaded_exactly() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(IDENTITY_KEY_FILE);

        let created = load_or_create_seed_at(&path).unwrap();
        let reloaded = load_or_create_seed_at(&path).unwrap();

        assert_eq!(reloaded, created);
        assert_eq!(std::fs::read_to_string(path).unwrap(), hex::encode(created));
        assert_ne!(created, [0; 32]);
    }

    #[test]
    fn malformed_seed_is_an_error_instead_of_a_new_identity() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(IDENTITY_KEY_FILE);
        std::fs::write(&path, "00").unwrap();

        let error = load_or_create_seed_at(&path).unwrap_err();

        assert!(error.contains("expected 64 hexadecimal characters"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "00");
    }

    #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
    #[test]
    fn every_identity_role_is_stable_and_distinct_for_one_seed() {
        let seed = [0x5A; 32];
        let roles = [
            IdentityRole::HostTransport,
            IdentityRole::ClientTransport,
            IdentityRole::Leaderboard,
        ];

        for role in roles {
            let first = derive_role_seed(&seed, role);
            let second = derive_role_seed(&seed, role);
            assert_eq!(first, second, "{role:?} must be stable for one seed");
            assert_ne!(first, seed, "{role:?} must not use the root seed itself");
        }
        for (index, role) in roles.iter().enumerate() {
            for other in &roles[index + 1..] {
                assert_ne!(
                    derive_role_seed(&seed, *role),
                    derive_role_seed(&seed, *other),
                    "{role:?} and {other:?} must not share a seed"
                );
            }
        }
    }

    /// A changed domain tag silently rotates an identity, so every derived
    /// seed is pinned. The `0x57` client row is the joining-client key that
    /// predates role separation. The frozen-vector assertions cover every
    /// compiled role; the transport rows exist only where the variants do.
    #[test]
    fn identity_role_domains_are_frozen() {
        let zero = [0x00; 32];
        let repeats = [0x57; 32];
        #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
        assert_eq!(
            hex::encode(derive_role_seed(&zero, IdentityRole::HostTransport)),
            "f24b35450c89d131e3df81c55a7c7a1c4b1d43b583a8feb03dbc577e5f9a9cf8"
        );
        #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
        assert_eq!(
            hex::encode(derive_role_seed(&zero, IdentityRole::ClientTransport)),
            "4f2e6ef621bab9ac3bd98821e3847fcf3ff7a0c1b7047922b74db3a004ffd028"
        );
        assert_eq!(
            hex::encode(derive_role_seed(&zero, IdentityRole::Leaderboard)),
            "a0c19bccd9c35446dd7b087e131b94332da985375020f75418a6638bd2b9cf1a"
        );
        #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
        assert_eq!(
            hex::encode(derive_role_seed(&repeats, IdentityRole::HostTransport)),
            "b1a31fd76fcda01b6a7c1ad38a1017153061212cb990f1ea75e4b2073592b572"
        );
        #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
        assert_eq!(
            hex::encode(derive_role_seed(&repeats, IdentityRole::ClientTransport)),
            "916a78fa8656deb332fd962d0a3db035db7f28ef4f5df60291ece725c90cb550"
        );
        assert_eq!(
            hex::encode(derive_role_seed(&repeats, IdentityRole::Leaderboard)),
            "6cd4e26c11098cff9902dd93250125fb08144fb33d3534636812b8797d6cf9fe"
        );
    }

    #[cfg(all(feature = "multiplayer", not(target_arch = "wasm32")))]
    #[test]
    fn client_transport_role_keeps_the_existing_joining_client_key() {
        assert_eq!(
            hex::encode(derive_role_seed(&[0x57; 32], IdentityRole::ClientTransport)),
            "916a78fa8656deb332fd962d0a3db035db7f28ef4f5df60291ece725c90cb550"
        );
    }
}
