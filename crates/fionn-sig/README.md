<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# fionn-sig

Detached digital signatures over **opaque messages**, generic over the algorithm
— mechanism only.

Companion to [`fionn-cas`](../fionn-cas): a content root proves *what* content is
(tamper evidence); a signature proves *who* committed it (non-repudiation).

`fionn-sig` owns only the mechanism:

- Messages and keys are opaque `&[u8]`; the crate never interprets them.
- Generic over the algorithm ([`SignatureScheme`](src/lib.rs)); no cryptographic
  dependency by default. Enable the `ed25519` feature for a ready-made
  `Ed25519Scheme`, or implement the trait for any algorithm.
- Key generation, storage, and identity binding are the caller's.

```rust
use fionn_sig::{Ed25519Scheme, SignatureScheme};

let secret = [7u8; 32];                                  // caller-owned seed
let public = Ed25519Scheme::public_key(&secret).unwrap();
let sig = Ed25519Scheme.sign(b"compaction-root", &secret).unwrap();
assert!(Ed25519Scheme.verify(b"compaction-root", &sig, &public).unwrap());
assert!(!Ed25519Scheme.verify(b"tampered", &sig, &public).unwrap());
```

`verify` returns `Ok(false)` for a well-formed but incorrect signature; `Err`
only for malformed key/signature bytes.
