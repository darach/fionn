<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# fionn-cas

Content-addressed accumulation over **opaque byte leaves** — a canonical Merkle
root with domain separation and verifiable inclusion proofs.

`fionn-cas` owns *mechanism, never policy*:

- Leaves are opaque `&[u8]`; the crate knows nothing of JSON, tapes, evidence,
  epochs, schemas, or retention.
- It never sorts, selects, or deduplicates — ordering is the caller's
  canonicalization decision.
- It is generic over the hash ([`HashScheme`](src/lib.rs)); no cryptographic
  dependency by default. Enable the `sha256` feature for a ready-made
  `Sha256Scheme`.

## Canonical shape

- Leaf: `H(0x00 ‖ bytes)`
- Node: `H(0x01 ‖ left ‖ right)`
- Built level by level; an odd trailing node is **promoted** (never duplicated).
- Single leaf ⇒ root is its leaf digest; empty input ⇒ no root (`None`).

```rust
use fionn_cas::{content_root, inclusion_proof, verify_proof, Sha256Scheme};

let leaves = [b"a".as_slice(), b"b", b"c"];      // caller-chosen order
let root  = content_root(&Sha256Scheme, leaves).unwrap();
let proof = inclusion_proof(&Sha256Scheme, leaves, 1).unwrap();
assert!(verify_proof(&Sha256Scheme, &root, b"b", &proof));
```

Consumers layer their own policy on top — e.g. building leaves from
schema-filtered content hashes, ordering them by JSON path, and binding the root
to their own identifiers and epochs. None of that lives here.
