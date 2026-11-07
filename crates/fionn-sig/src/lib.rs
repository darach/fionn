// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Detached digital signatures over opaque messages — **mechanism only**.
//!
//! Companion to `fionn-cas`: where a content root proves *what* content is (tamper
//! evidence), a signature proves *who* committed it (non-repudiation). This crate
//! owns only the mechanism — a [`SignatureScheme`] over opaque `&[u8]` messages
//! and **caller-owned key bytes**. It embeds no key management, no identity, and
//! no algorithm by default:
//!
//! - Messages and keys are opaque bytes; the crate never interprets them.
//! - It is **generic over the algorithm** ([`SignatureScheme`]); it pulls in no
//!   cryptographic dependency by default. A concrete Ed25519 scheme is available
//!   behind the `ed25519` feature; callers may implement the trait for any
//!   algorithm.
//! - Key generation, storage, and identity binding are the caller's — this crate
//!   only signs and verifies given bytes.
//!
//! Typical use: sign a `fionn_cas::content_root` (hex or raw bytes) with a node
//! key so a lineage proof is non-repudiable, and verify it at a policy boundary.
//!
//! ```
//! # #[cfg(feature = "ed25519")] {
//! use fionn_sig::{Ed25519Scheme, SignatureScheme};
//! let secret = [7u8; 32]; // caller-owned seed
//! let public = Ed25519Scheme::public_key(&secret).unwrap();
//! let sig = Ed25519Scheme.sign(b"compaction-root", &secret).unwrap();
//! assert!(Ed25519Scheme.verify(b"compaction-root", &sig, &public).unwrap());
//! assert!(!Ed25519Scheme.verify(b"tampered", &sig, &public).unwrap());
//! # }
//! ```

use core::fmt;

/// A malformed key or signature *encoding*.
///
/// A cryptographically **invalid** (but well-formed) signature is not an error —
/// [`SignatureScheme::verify`] returns `Ok(false)` for that. `Err` is reserved for
/// bytes that cannot be parsed as a key/signature at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigError {
    /// A key was the wrong length or otherwise unparseable.
    BadKey,
    /// A signature was the wrong length or otherwise unparseable.
    BadSignature,
}

impl fmt::Display for SigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadKey => f.write_str("malformed signing/verifying key"),
            Self::BadSignature => f.write_str("malformed signature"),
        }
    }
}

impl std::error::Error for SigError {}

/// A detached-signature scheme. Keys are opaque bytes owned by the caller.
///
/// `fionn-sig` owns the mechanism; the implementor owns the algorithm and key
/// format. Verification MUST be deterministic.
pub trait SignatureScheme {
    /// The detached signature type (e.g. `[u8; 64]` for Ed25519).
    type Signature: AsRef<[u8]>;

    /// Sign `message` with `secret_key`.
    ///
    /// # Errors
    /// [`SigError::BadKey`] if `secret_key` is malformed.
    fn sign(&self, message: &[u8], secret_key: &[u8]) -> Result<Self::Signature, SigError>;

    /// Verify `signature` over `message` against `public_key`.
    ///
    /// `Ok(true)` for a valid signature, `Ok(false)` for a well-formed but
    /// incorrect one.
    ///
    /// # Errors
    /// [`SigError::BadKey`] / [`SigError::BadSignature`] if the key or signature
    /// bytes are malformed (not merely incorrect).
    fn verify(&self, message: &[u8], signature: &[u8], public_key: &[u8])
    -> Result<bool, SigError>;
}

/// Ed25519 signature scheme, available behind the `ed25519` feature.
#[cfg(feature = "ed25519")]
mod ed25519 {
    use super::{SigError, SignatureScheme};
    use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

    /// An Ed25519 [`SignatureScheme`].
    ///
    /// Secret key = 32-byte seed, public key = 32 bytes, signature = 64 bytes.
    /// Verification is strict (rejects non-canonical signatures / malleability).
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Ed25519Scheme;

    impl Ed25519Scheme {
        /// Derive the 32-byte public key from a 32-byte secret seed.
        ///
        /// # Errors
        /// [`SigError::BadKey`] if `secret_key` is not 32 bytes.
        pub fn public_key(secret_key: &[u8]) -> Result<[u8; 32], SigError> {
            let seed: [u8; 32] = secret_key.try_into().map_err(|_| SigError::BadKey)?;
            Ok(SigningKey::from_bytes(&seed).verifying_key().to_bytes())
        }
    }

    impl SignatureScheme for Ed25519Scheme {
        type Signature = [u8; 64];

        fn sign(&self, message: &[u8], secret_key: &[u8]) -> Result<[u8; 64], SigError> {
            let seed: [u8; 32] = secret_key.try_into().map_err(|_| SigError::BadKey)?;
            Ok(SigningKey::from_bytes(&seed).sign(message).to_bytes())
        }

        fn verify(
            &self,
            message: &[u8],
            signature: &[u8],
            public_key: &[u8],
        ) -> Result<bool, SigError> {
            let pk: [u8; 32] = public_key.try_into().map_err(|_| SigError::BadKey)?;
            let vk = VerifyingKey::from_bytes(&pk).map_err(|_| SigError::BadKey)?;
            let sig_bytes: [u8; 64] = signature.try_into().map_err(|_| SigError::BadSignature)?;
            let sig = Signature::from_bytes(&sig_bytes);
            Ok(vk.verify_strict(message, &sig).is_ok())
        }
    }
}

#[cfg(feature = "ed25519")]
pub use ed25519::Ed25519Scheme;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    /// A toy, INSECURE symmetric scheme (public key == secret key) used only to
    /// exercise the trait mechanism without the `ed25519` feature.
    struct Toy;

    fn keyed(message: &[u8], key: &[u8]) -> [u8; 8] {
        let mut h = DefaultHasher::new();
        key.hash(&mut h);
        message.hash(&mut h);
        h.finish().to_le_bytes()
    }

    impl SignatureScheme for Toy {
        type Signature = [u8; 8];
        fn sign(&self, message: &[u8], secret_key: &[u8]) -> Result<[u8; 8], SigError> {
            if secret_key.len() != 4 {
                return Err(SigError::BadKey);
            }
            Ok(keyed(message, secret_key))
        }
        fn verify(
            &self,
            message: &[u8],
            signature: &[u8],
            public_key: &[u8],
        ) -> Result<bool, SigError> {
            if public_key.len() != 4 {
                return Err(SigError::BadKey);
            }
            let sig: [u8; 8] = signature.try_into().map_err(|_| SigError::BadSignature)?;
            Ok(keyed(message, public_key) == sig)
        }
    }

    #[test]
    fn trait_roundtrips_and_rejects() {
        let key = *b"k123";
        let sig = Toy.sign(b"root", &key).unwrap();
        assert!(Toy.verify(b"root", &sig, &key).unwrap(), "valid ⇒ true");
        assert!(
            !Toy.verify(b"other", &sig, &key).unwrap(),
            "wrong message ⇒ false"
        );
        assert!(
            !Toy.verify(b"root", &sig, b"diff").unwrap(),
            "wrong key ⇒ false"
        );
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(
            !Toy.verify(b"root", &bad, &key).unwrap(),
            "tampered sig ⇒ false"
        );
        assert_eq!(Toy.sign(b"x", b"toolong!").unwrap_err(), SigError::BadKey);
        assert_eq!(
            Toy.verify(b"x", b"short", &key).unwrap_err(),
            SigError::BadSignature
        );
    }

    #[cfg(feature = "ed25519")]
    #[test]
    fn ed25519_roundtrips_and_rejects() {
        let secret = [7u8; 32];
        let public = Ed25519Scheme::public_key(&secret).unwrap();
        let sig = Ed25519Scheme.sign(b"compaction-root", &secret).unwrap();

        assert!(
            Ed25519Scheme
                .verify(b"compaction-root", &sig, &public)
                .unwrap()
        );
        // Wrong message.
        assert!(!Ed25519Scheme.verify(b"tampered", &sig, &public).unwrap());
        // Wrong key.
        let other = Ed25519Scheme::public_key(&[9u8; 32]).unwrap();
        assert!(
            !Ed25519Scheme
                .verify(b"compaction-root", &sig, &other)
                .unwrap()
        );
        // Tampered signature.
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(
            !Ed25519Scheme
                .verify(b"compaction-root", &bad, &public)
                .unwrap()
        );
        // Malformed key / signature ⇒ Err, not false.
        assert_eq!(
            Ed25519Scheme.sign(b"x", &[0u8; 10]).unwrap_err(),
            SigError::BadKey
        );
        assert_eq!(
            Ed25519Scheme.verify(b"x", &[0u8; 10], &public).unwrap_err(),
            SigError::BadSignature
        );
    }

    #[cfg(feature = "ed25519")]
    #[test]
    fn ed25519_public_key_rejects_bad_length() {
        assert_eq!(
            Ed25519Scheme::public_key(&[0u8; 31]).unwrap_err(),
            SigError::BadKey
        );
    }
}

/// ECDSA over NIST P-256, available behind the `p256` feature.
///
/// **This exists for keys held in an HSM.** AWS KMS signs ECDSA and RSA and does not sign
/// Ed25519, so a provider key that never leaves the device cannot be Ed25519. The half that
/// matters here is `verify`: signing happens inside the HSM, which is why
/// [`SignatureScheme::sign`] — taking a secret key as bytes — cannot express it and a
/// separate signer port does.
///
/// `sign` is implemented anyway, for tests and for software-held P-256 keys. Its presence
/// is not an invitation to hold a provider key in memory.
#[cfg(feature = "p256")]
mod ecdsa_p256 {
    use super::{SigError, SignatureScheme};
    use p256::ecdsa::signature::{Signer, Verifier};
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

    /// An ECDSA P-256 [`SignatureScheme`].
    ///
    /// Secret key = 32-byte scalar, public key = 33-byte SEC1 compressed point, signature =
    /// 64 bytes of fixed-width `r || s`.
    ///
    /// **Compressed SEC1 for the public key, and fixed-width for the signature**, both
    /// deliberately: uncompressed points and DER signatures are variable-length and have
    /// multiple encodings of the same value, which turns a byte comparison into a
    /// malleability question. A key that is bound into a signed message — as
    /// `BeltPosition.public_key` is — must have exactly one encoding, or the binding is
    /// over bytes rather than over the key.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct EcdsaP256Scheme;

    impl EcdsaP256Scheme {
        /// Derive the 33-byte compressed public key from a 32-byte secret scalar.
        ///
        /// # Errors
        /// [`SigError::BadKey`] if `secret_key` is not a valid P-256 scalar.
        pub fn public_key(secret_key: &[u8]) -> Result<[u8; 33], SigError> {
            let sk = SigningKey::from_slice(secret_key).map_err(|_| SigError::BadKey)?;
            let point = sk.verifying_key().to_sec1_point(true);
            point.as_bytes().try_into().map_err(|_| SigError::BadKey)
        }
    }

    impl SignatureScheme for EcdsaP256Scheme {
        type Signature = [u8; 64];

        fn sign(&self, message: &[u8], secret_key: &[u8]) -> Result<[u8; 64], SigError> {
            let sk = SigningKey::from_slice(secret_key).map_err(|_| SigError::BadKey)?;
            let sig: Signature = sk.sign(message);
            Ok(sig.to_bytes().into())
        }

        fn verify(
            &self,
            message: &[u8],
            signature: &[u8],
            public_key: &[u8],
        ) -> Result<bool, SigError> {
            let vk = VerifyingKey::from_sec1_bytes(public_key).map_err(|_| SigError::BadKey)?;
            let sig = Signature::from_slice(signature).map_err(|_| SigError::BadSignature)?;
            Ok(vk.verify(message, &sig).is_ok())
        }
    }
}

#[cfg(feature = "p256")]
pub use ecdsa_p256::EcdsaP256Scheme;
