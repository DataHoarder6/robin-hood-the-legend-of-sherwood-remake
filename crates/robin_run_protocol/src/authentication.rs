//! Cryptographic policy shared by independent ranked trust boundaries.
//! Callers must still validate document shape, authorization and local evidence.

use crate::{PublicKey32, Signature64};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignatureVerificationError {
    #[error("invalid Ed25519 public key")]
    InvalidPublicKey,
    #[error("invalid Ed25519 signature")]
    InvalidSignature,
}

pub fn verify_ed25519_strict(
    public_key: &[u8; 32],
    signature: &[u8; 64],
    message: &[u8],
) -> Result<(), SignatureVerificationError> {
    let key = ed25519_dalek::VerifyingKey::from_bytes(public_key)
        .map_err(|_| SignatureVerificationError::InvalidPublicKey)?;
    key.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
        .map_err(|_| SignatureVerificationError::InvalidSignature)
}

/// Strict verification over the protocol's exact wire primitives.
///
/// The typed form keeps a caller holding an endpoint id's public key bytes
/// from mixing up the key and signature arguments; the policy is identical to
/// [`verify_ed25519_strict`].
pub fn verify_ed25519_strict_typed(
    public_key: &PublicKey32,
    signature: &Signature64,
    message: &[u8],
) -> Result<(), SignatureVerificationError> {
    verify_ed25519_strict(public_key.as_bytes(), signature.as_bytes(), message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer as _, SigningKey};

    #[test]
    fn strict_policy_binds_exact_message_and_rejects_weak_identity_key() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let signature = key.sign(b"exact").to_bytes();
        assert!(
            verify_ed25519_strict(&key.verifying_key().to_bytes(), &signature, b"exact").is_ok()
        );
        assert!(
            verify_ed25519_strict(&key.verifying_key().to_bytes(), &signature, b"changed").is_err()
        );
        let mut identity = [0; 32];
        identity[0] = 1;
        let mut weak_signature = [0; 64];
        weak_signature[..32].copy_from_slice(&identity);
        assert_eq!(
            verify_ed25519_strict(&identity, &weak_signature, b"exact"),
            Err(SignatureVerificationError::InvalidSignature)
        );
    }

    #[test]
    fn typed_verification_binds_a_claim_to_one_endpoint_key() {
        let host = SigningKey::from_bytes(&[9; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let signature = Signature64::from_bytes(host.sign(b"listing").to_bytes());
        let host_key = PublicKey32::from_bytes(host.verifying_key().to_bytes());
        let other_key = PublicKey32::from_bytes(other.verifying_key().to_bytes());
        assert!(verify_ed25519_strict_typed(&host_key, &signature, b"listing").is_ok());
        assert_eq!(
            verify_ed25519_strict_typed(&other_key, &signature, b"listing"),
            Err(SignatureVerificationError::InvalidSignature)
        );
        assert_eq!(
            verify_ed25519_strict_typed(&host_key, &signature, b"changed"),
            Err(SignatureVerificationError::InvalidSignature)
        );
    }
}
