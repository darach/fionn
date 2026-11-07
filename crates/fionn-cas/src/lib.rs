// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Content-addressed accumulation over opaque byte leaves.
//!
//! This crate owns exactly one thing: the *canonical shape* of a
//! content-addressed Merkle accumulator — the domain-separated framing, the
//! deterministic fold, and inclusion proofs. It owns **mechanism, never
//! policy**:
//!
//! - Leaves are opaque `&[u8]`. The crate never interprets them, and knows
//!   nothing of JSON, tapes, evidence, epochs, schemas, or retention.
//! - The crate **does not sort, select, or deduplicate** leaves. Ordering is
//!   the caller's — it is a canonicalization *policy* decision (e.g. "sort by
//!   JSON path") that lives with the consumer, not here.
//! - The crate is **generic over the hash** ([`HashScheme`]); it picks no
//!   algorithm and pulls in no cryptographic dependency by default. Callers
//!   inject the digest (a SHA-256 helper is available behind the `sha256`
//!   feature).
//!
//! What the crate *does* own is the part worth centralizing: a single canonical
//! tree encoding with second-preimage hygiene (distinct leaf/interior domain
//! prefixes, RFC 6962 style), so consumers cannot foot-gun a second-preimage
//! attack, plus verifiable inclusion proofs.
//!
//! # Canonical shape
//!
//! - Leaf digest: `H(0x00 ‖ leaf_bytes)`.
//! - Interior node: `H(0x01 ‖ left ‖ right)`.
//! - The tree is built level by level, left to right; an odd node at the end of
//!   a level is **promoted** unchanged to the next level (it is *not*
//!   duplicated — duplication is the classic Merkle malleability bug).
//! - A single leaf's root is its leaf digest. An empty input has no root
//!   ([`content_root`] returns `None`); whether "no leaves" is meaningful is a
//!   policy question for the caller.
//!
//! ```
//! # #[cfg(feature = "sha256")] {
//! use fionn_cas::{content_root, inclusion_proof, verify_proof, Sha256Scheme};
//! let leaves = [b"a".as_slice(), b"b", b"c"]; // caller-chosen order
//! let root = content_root(&Sha256Scheme, leaves).unwrap();
//! let proof = inclusion_proof(&Sha256Scheme, leaves, 1).unwrap();
//! assert!(verify_proof(&Sha256Scheme, &root, b"b", &proof));
//! assert!(!verify_proof(&Sha256Scheme, &root, b"x", &proof));
//! # }
//! ```

/// Domain-separation prefix for leaf hashing.
const LEAF_DOMAIN: &[u8] = &[0x00];
/// Domain-separation prefix for interior-node hashing.
const NODE_DOMAIN: &[u8] = &[0x01];

/// A caller-supplied hashing scheme.
///
/// `fionn-cas` owns the tree shape and the domain-separated framing; the
/// implementor owns the algorithm. Implementations MUST hash exactly the
/// ordered concatenation of `parts`, and MUST be deterministic. The crate never
/// inspects digest bytes beyond equality.
pub trait HashScheme {
    /// The digest produced by this scheme (e.g. `[u8; 32]` for SHA-256).
    type Digest: AsRef<[u8]> + Clone + PartialEq;

    /// Hash the ordered concatenation of `parts`.
    fn hash(&self, parts: &[&[u8]]) -> Self::Digest;
}

/// One bottom-up step of an [`InclusionProof`]: a sibling digest and the side it
/// sits on relative to the running accumulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofStep<D> {
    /// The sibling digest to combine with the running accumulator.
    pub sibling: D,
    /// `true` if `sibling` is the left operand (accumulator is on the right).
    pub sibling_on_left: bool,
}

/// A proof that a leaf is committed under a [`content_root`], as an ordered
/// list of sibling steps from the leaf up to the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InclusionProof<D> {
    /// Bottom-up sibling steps from the leaf to the root.
    pub steps: Vec<ProofStep<D>>,
}

/// Hash a leaf with the leaf domain prefix.
fn leaf_digest<H: HashScheme>(scheme: &H, bytes: &[u8]) -> H::Digest {
    scheme.hash(&[LEAF_DOMAIN, bytes])
}

/// Hash an interior node with the node domain prefix.
fn node_digest<H: HashScheme>(scheme: &H, left: &[u8], right: &[u8]) -> H::Digest {
    scheme.hash(&[NODE_DOMAIN, left, right])
}

/// Fold one level into the next using the promote-odd rule.
fn fold_level<H: HashScheme>(scheme: &H, level: &[H::Digest]) -> Vec<H::Digest> {
    let mut next = Vec::with_capacity(level.len().div_ceil(2));
    let mut i = 0;
    while i + 1 < level.len() {
        next.push(node_digest(
            scheme,
            level[i].as_ref(),
            level[i + 1].as_ref(),
        ));
        i += 2;
    }
    if i < level.len() {
        // Odd node at the end of the level: promote unchanged (never duplicate).
        next.push(level[i].clone());
    }
    next
}

/// Compute the content-addressed root over `leaves`, in the order given.
///
/// Returns `None` if there are no leaves. The crate never sorts or deduplicates:
/// a different leaf order yields a different root by design.
#[must_use]
pub fn content_root<H, L, I>(scheme: &H, leaves: I) -> Option<H::Digest>
where
    H: HashScheme,
    L: AsRef<[u8]>,
    I: IntoIterator<Item = L>,
{
    let mut level: Vec<H::Digest> = leaves
        .into_iter()
        .map(|leaf| leaf_digest(scheme, leaf.as_ref()))
        .collect();
    if level.is_empty() {
        return None;
    }
    while level.len() > 1 {
        level = fold_level(scheme, &level);
    }
    level.into_iter().next()
}

/// Build an inclusion proof for the leaf at `index`, using the same `leaves` and
/// order that produced the root. Returns `None` if `leaves` is empty or `index`
/// is out of range.
#[must_use]
pub fn inclusion_proof<H, L, I>(
    scheme: &H,
    leaves: I,
    index: usize,
) -> Option<InclusionProof<H::Digest>>
where
    H: HashScheme,
    L: AsRef<[u8]>,
    I: IntoIterator<Item = L>,
{
    let mut level: Vec<H::Digest> = leaves
        .into_iter()
        .map(|leaf| leaf_digest(scheme, leaf.as_ref()))
        .collect();
    if index >= level.len() {
        return None;
    }

    let mut idx = index;
    let mut steps = Vec::new();
    while level.len() > 1 {
        let on_right = idx % 2 == 1;
        if on_right {
            // Sibling is the left neighbour (always present when idx is odd).
            steps.push(ProofStep {
                sibling: level[idx - 1].clone(),
                sibling_on_left: true,
            });
        } else if idx + 1 < level.len() {
            // Sibling is the right neighbour.
            steps.push(ProofStep {
                sibling: level[idx + 1].clone(),
                sibling_on_left: false,
            });
        }
        // else: idx is an odd-one-out promoted node — no step this level.
        idx /= 2;
        level = fold_level(scheme, &level);
    }

    Some(InclusionProof { steps })
}

/// Verify that `leaf` is committed under `root` via `proof`.
#[must_use]
pub fn verify_proof<H, L>(
    scheme: &H,
    root: &H::Digest,
    leaf: L,
    proof: &InclusionProof<H::Digest>,
) -> bool
where
    H: HashScheme,
    L: AsRef<[u8]>,
{
    let mut acc = leaf_digest(scheme, leaf.as_ref());
    for step in &proof.steps {
        acc = if step.sibling_on_left {
            node_digest(scheme, step.sibling.as_ref(), acc.as_ref())
        } else {
            node_digest(scheme, acc.as_ref(), step.sibling.as_ref())
        };
    }
    &acc == root
}

/// A materialized Merkle tree over a fixed set of leaves.
///
/// Building the tree once amortizes proof generation: [`content_root`] and the
/// free [`inclusion_proof`] each rebuild the whole tree per call (`O(n)`), which
/// is wasteful when many proofs are drawn from the *same* leaf set. Build a
/// `MerkleTree` once, then [`MerkleTree::proof`] is `O(log n)` (it only walks
/// the stored levels — no re-hashing).
///
/// The tree uses the identical canonical shape as [`content_root`], so its
/// [`root`](MerkleTree::root) equals `content_root` over the same leaves and its
/// proofs verify with [`verify_proof`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleTree<D> {
    /// `levels[0]` is the leaf-digest level; each subsequent level is the fold
    /// of the one below; the final level holds the single root digest.
    levels: Vec<Vec<D>>,
}

impl<D: Clone> MerkleTree<D> {
    /// Build the tree over `leaves`, in the order given. Returns `None` if there
    /// are no leaves. Like [`content_root`], leaves are never sorted or
    /// deduplicated.
    #[must_use]
    pub fn build<H, L, I>(scheme: &H, leaves: I) -> Option<Self>
    where
        H: HashScheme<Digest = D>,
        L: AsRef<[u8]>,
        I: IntoIterator<Item = L>,
    {
        let leaf_level: Vec<D> = leaves
            .into_iter()
            .map(|leaf| leaf_digest(scheme, leaf.as_ref()))
            .collect();
        if leaf_level.is_empty() {
            return None;
        }
        let mut levels = vec![leaf_level];
        loop {
            let top = &levels[levels.len() - 1];
            if top.len() <= 1 {
                break;
            }
            let next = fold_level(scheme, top);
            levels.push(next);
        }
        Some(Self { levels })
    }

    /// The root digest. Equal to [`content_root`] over the same leaves.
    #[must_use]
    pub fn root(&self) -> &D {
        // Invariant: `build` only produces a tree whose top level is one node.
        let top = &self.levels[self.levels.len() - 1];
        &top[0]
    }

    /// The number of leaves committed by this tree.
    #[must_use]
    pub fn leaf_count(&self) -> usize {
        self.levels[0].len()
    }

    /// An inclusion proof for the leaf at `index`, in `O(log n)` (no re-hashing).
    /// Returns `None` if `index` is out of range.
    #[must_use]
    pub fn proof(&self, index: usize) -> Option<InclusionProof<D>> {
        if index >= self.levels[0].len() {
            return None;
        }
        let mut idx = index;
        let mut steps = Vec::new();
        for level in &self.levels {
            if level.len() <= 1 {
                break; // root level
            }
            let on_right = idx % 2 == 1;
            if on_right {
                steps.push(ProofStep {
                    sibling: level[idx - 1].clone(),
                    sibling_on_left: true,
                });
            } else if idx + 1 < level.len() {
                steps.push(ProofStep {
                    sibling: level[idx + 1].clone(),
                    sibling_on_left: false,
                });
            }
            idx /= 2;
        }
        Some(InclusionProof { steps })
    }
}

/// SHA-256 [`HashScheme`], available behind the `sha256` feature.
#[cfg(feature = "sha256")]
mod sha256 {
    use super::HashScheme;
    use sha2::{Digest, Sha256};

    /// A [`HashScheme`] backed by SHA-256, producing a 32-byte digest.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Sha256Scheme;

    impl HashScheme for Sha256Scheme {
        type Digest = [u8; 32];

        fn hash(&self, parts: &[&[u8]]) -> [u8; 32] {
            let mut hasher = Sha256::new();
            for part in parts {
                hasher.update(part);
            }
            hasher.finalize().into()
        }
    }
}

#[cfg(feature = "sha256")]
pub use sha256::Sha256Scheme;

/// BLAKE3 [`HashScheme`], available behind the `blake3` feature.
#[cfg(feature = "blake3")]
mod blake3_scheme {
    use super::HashScheme;

    /// A [`HashScheme`] backed by BLAKE3, producing a 32-byte digest. BLAKE3 is
    /// SIMD-accelerated and usually far faster than SHA-256 for the same input.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Blake3Scheme;

    impl HashScheme for Blake3Scheme {
        type Digest = [u8; 32];

        fn hash(&self, parts: &[&[u8]]) -> [u8; 32] {
            let mut hasher = blake3::Hasher::new();
            for part in parts {
                hasher.update(part);
            }
            *hasher.finalize().as_bytes()
        }
    }
}

#[cfg(feature = "blake3")]
pub use blake3_scheme::Blake3Scheme;

/// Below this many nodes, a level is folded (and leaves hashed) serially: rayon's
/// per-call scheduling overhead dwarfs the work otherwise, so parallelism only
/// pays on large inputs. Measured on a 32-core box: naive full-parallel is ~80x
/// *slower* than serial at 1024 leaves and still ~4x slower at 16k; the win only
/// appears in the hundred-thousands (~6.5x at 262k). This gate keeps small/mid
/// inputs on the serial path (parity) and parallelizes only the large levels.
#[cfg(feature = "parallel")]
const PARALLEL_THRESHOLD: usize = 65_536;

/// Data-parallel construction via rayon, behind the `parallel` feature.
#[cfg(feature = "parallel")]
mod parallel {
    use super::{HashScheme, MerkleTree, PARALLEL_THRESHOLD, fold_level_par, leaf_digest};
    use rayon::prelude::*;

    /// Hash a leaf level, in parallel only when it is large enough to pay for it.
    fn hash_leaves<H, L>(scheme: &H, leaves: &[L]) -> Vec<H::Digest>
    where
        H: HashScheme + Sync,
        H::Digest: Send,
        L: AsRef<[u8]> + Sync,
    {
        if leaves.len() >= PARALLEL_THRESHOLD {
            leaves
                .par_iter()
                .map(|leaf| leaf_digest(scheme, leaf.as_ref()))
                .collect()
        } else {
            leaves
                .iter()
                .map(|leaf| leaf_digest(scheme, leaf.as_ref()))
                .collect()
        }
    }

    /// Parallel [`content_root`](super::content_root).
    ///
    /// Produces the identical root as the serial version (same canonical shape),
    /// parallelizing only the levels large enough to benefit; small inputs run
    /// fully serial, so this is never slower than [`content_root`](super::content_root).
    #[must_use]
    pub fn content_root_par<H, L>(scheme: &H, leaves: &[L]) -> Option<H::Digest>
    where
        H: HashScheme + Sync,
        H::Digest: Send + Sync,
        L: AsRef<[u8]> + Sync,
    {
        if leaves.is_empty() {
            return None;
        }
        let mut level = hash_leaves(scheme, leaves);
        while level.len() > 1 {
            level = fold_level_par(scheme, &level);
        }
        level.into_iter().next()
    }

    impl<D: Clone + Send + Sync> MerkleTree<D> {
        /// Parallel [`build`](MerkleTree::build).
        ///
        /// Produces a tree identical to the serial constructor, parallelizing
        /// only large levels.
        #[must_use]
        pub fn build_par<H, L>(scheme: &H, leaves: &[L]) -> Option<Self>
        where
            H: HashScheme<Digest = D> + Sync,
            L: AsRef<[u8]> + Sync,
        {
            if leaves.is_empty() {
                return None;
            }
            let mut levels = vec![hash_leaves(scheme, leaves)];
            loop {
                let top = &levels[levels.len() - 1];
                if top.len() <= 1 {
                    break;
                }
                let next = fold_level_par(scheme, top);
                levels.push(next);
            }
            Some(Self { levels })
        }
    }
}

#[cfg(feature = "parallel")]
pub use parallel::content_root_par;

/// Parallel level fold, gated by [`PARALLEL_THRESHOLD`].
///
/// Each output node is independent, so `par_chunks(2)` preserves both order and
/// the promote-odd rule (a lone final node clones). Small levels fold serially.
#[cfg(feature = "parallel")]
fn fold_level_par<H>(scheme: &H, level: &[H::Digest]) -> Vec<H::Digest>
where
    H: HashScheme + Sync,
    H::Digest: Send + Sync,
{
    use rayon::prelude::*;
    if level.len() < PARALLEL_THRESHOLD {
        return fold_level(scheme, level);
    }
    level
        .par_chunks(2)
        .map(|pair| {
            if pair.len() == 2 {
                node_digest(scheme, pair[0].as_ref(), pair[1].as_ref())
            } else {
                pair[0].clone()
            }
        })
        .collect()
}

// Append-only accumulator (Merkle Mountain Range) for streaming workloads.
mod mmr;
pub use mmr::Mmr;

// Off-by-default prototype parked for reference (batch multiproofs). Isolated so
// the stable API and default builds are unaffected; see the module docs.
#[cfg(feature = "experimental")]
pub mod experimental;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    /// Deterministic non-cryptographic scheme so tests run with default
    /// features. `Hash` on `&[u8]` is length-prefixed, so parts are
    /// self-delimiting — good enough to exercise structure and separation.
    struct MockScheme;
    impl HashScheme for MockScheme {
        type Digest = [u8; 8];
        fn hash(&self, parts: &[&[u8]]) -> [u8; 8] {
            let mut h = DefaultHasher::new();
            for part in parts {
                part.hash(&mut h);
            }
            h.finish().to_le_bytes()
        }
    }

    fn leaf(b: &[u8]) -> [u8; 8] {
        leaf_digest(&MockScheme, b)
    }
    fn node(l: [u8; 8], r: [u8; 8]) -> [u8; 8] {
        node_digest(&MockScheme, l.as_ref(), r.as_ref())
    }

    /// From-spec RFC 6962 (Certificate Transparency) Merkle Tree Hash — the
    /// oracle for the shape guard below. Splits at the largest power of two `< n`.
    fn rfc6962<H: HashScheme, L: AsRef<[u8]>>(scheme: &H, leaves: &[L]) -> H::Digest {
        if leaves.len() == 1 {
            return leaf_digest(scheme, leaves[0].as_ref());
        }
        let mut k = 1usize;
        while k << 1 < leaves.len() {
            k <<= 1;
        }
        let left = rfc6962(scheme, &leaves[..k]);
        let right = rfc6962(scheme, &leaves[k..]);
        node_digest(scheme, left.as_ref(), right.as_ref())
    }

    /// REGRESSION GUARD: `content_root` must stay bit-identical to the RFC 6962
    /// Merkle Tree Hash at every size. A stored root freezes this shape, so any
    /// change to the fold that alters the root value must fail here. See
    /// `docs/research/content-root-shapes.md`.
    #[test]
    fn content_root_is_rfc6962_at_all_sizes() {
        for n in 1..=64usize {
            let ls: Vec<Vec<u8>> = (0..n)
                .map(|i| vec![u8::try_from(i % 251).unwrap(), 5])
                .collect();
            let ours = content_root(&MockScheme, &ls).unwrap();
            let ct = rfc6962(&MockScheme, &ls);
            assert_eq!(
                ours, ct,
                "content_root shape diverged from RFC 6962 at n={n}"
            );
        }
    }

    #[test]
    fn empty_has_no_root() {
        let leaves: [&[u8]; 0] = [];
        assert!(content_root(&MockScheme, leaves).is_none());
        assert!(inclusion_proof(&MockScheme, leaves, 0).is_none());
    }

    #[test]
    fn single_leaf_root_is_leaf_digest() {
        let root = content_root(&MockScheme, [b"x".as_slice()]).unwrap();
        assert_eq!(root, leaf(b"x"));
    }

    #[test]
    fn deterministic() {
        let a = content_root(&MockScheme, [b"a".as_slice(), b"b", b"c"]).unwrap();
        let b = content_root(&MockScheme, [b"a".as_slice(), b"b", b"c"]).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn order_matters_no_implicit_sorting() {
        // The crate must not sort; reversing the caller's order changes the root.
        let ab = content_root(&MockScheme, [b"a".as_slice(), b"b"]).unwrap();
        let ba = content_root(&MockScheme, [b"b".as_slice(), b"a"]).unwrap();
        assert_ne!(ab, ba);
    }

    #[test]
    fn leaf_node_domain_separation() {
        // A two-identical-leaf root must differ from a single leaf of the same
        // bytes: the interior node prefix must be in play.
        let one = content_root(&MockScheme, [b"x".as_slice()]).unwrap();
        let two = content_root(&MockScheme, [b"x".as_slice(), b"x"]).unwrap();
        assert_ne!(one, two);
        // And a node digest must not equal a leaf digest of concatenated bytes.
        assert_ne!(node(leaf(b"x"), leaf(b"x")), leaf(b"xx"));
    }

    #[test]
    fn known_structure_three_leaves_promote_odd() {
        // n=3: root = node(node(l0,l1), l2) under promote-odd.
        let root = content_root(&MockScheme, [b"a".as_slice(), b"b", b"c"]).unwrap();
        let expected = node(node(leaf(b"a"), leaf(b"b")), leaf(b"c"));
        assert_eq!(root, expected);
    }

    #[test]
    fn proofs_verify_for_every_index() {
        for n in [1usize, 2, 3, 4, 5, 7, 8, 9] {
            let leaves: Vec<Vec<u8>> = (0..n)
                .map(|i| vec![u8::try_from(i).unwrap(), 0xAA])
                .collect();
            let root = content_root(&MockScheme, &leaves).unwrap();
            for i in 0..n {
                let proof = inclusion_proof(&MockScheme, &leaves, i).unwrap();
                assert!(
                    verify_proof(&MockScheme, &root, &leaves[i], &proof),
                    "index {i} of {n} should verify"
                );
            }
            assert!(inclusion_proof(&MockScheme, &leaves, n).is_none());
        }
    }

    #[test]
    fn wrong_leaf_fails_verification() {
        let leaves = [b"a".as_slice(), b"b", b"c", b"d"];
        let root = content_root(&MockScheme, leaves).unwrap();
        let proof = inclusion_proof(&MockScheme, leaves, 2).unwrap();
        assert!(verify_proof(&MockScheme, &root, b"c", &proof));
        assert!(!verify_proof(&MockScheme, &root, b"z", &proof));
    }

    #[test]
    fn tampered_proof_fails_verification() {
        let leaves = [b"a".as_slice(), b"b", b"c", b"d"];
        let root = content_root(&MockScheme, leaves).unwrap();
        let mut proof = inclusion_proof(&MockScheme, leaves, 1).unwrap();
        assert!(!proof.steps.is_empty());
        // Flip a sibling side — must break the proof.
        proof.steps[0].sibling_on_left = !proof.steps[0].sibling_on_left;
        assert!(!verify_proof(&MockScheme, &root, b"b", &proof));
    }

    #[test]
    fn merkle_tree_matches_free_functions() {
        for n in [1usize, 2, 3, 5, 8, 9] {
            let leaves: Vec<Vec<u8>> = (0..n).map(|i| vec![u8::try_from(i).unwrap(), 7]).collect();
            let tree = MerkleTree::build(&MockScheme, &leaves).unwrap();
            let root = content_root(&MockScheme, &leaves).unwrap();
            // Cached tree root equals the free-function root.
            assert_eq!(tree.root(), &root);
            assert_eq!(tree.leaf_count(), n);
            for i in 0..n {
                // Cached proof equals the free-function proof, and verifies.
                let cached = tree.proof(i).unwrap();
                let free = inclusion_proof(&MockScheme, &leaves, i).unwrap();
                assert_eq!(cached, free, "proof mismatch at {i} of {n}");
                assert!(verify_proof(&MockScheme, tree.root(), &leaves[i], &cached));
            }
            assert!(tree.proof(n).is_none());
        }
    }

    #[test]
    fn merkle_tree_empty_is_none() {
        let leaves: [&[u8]; 0] = [];
        assert!(MerkleTree::build(&MockScheme, leaves).is_none());
    }

    #[test]
    fn merkle_tree_proof_rejects_wrong_leaf() {
        let leaves = [b"a".as_slice(), b"b", b"c", b"d"];
        let tree = MerkleTree::build(&MockScheme, leaves).unwrap();
        let proof = tree.proof(2).unwrap();
        assert!(verify_proof(&MockScheme, tree.root(), b"c", &proof));
        assert!(!verify_proof(&MockScheme, tree.root(), b"x", &proof));
    }

    #[test]
    fn wrong_root_fails_verification() {
        let leaves = [b"a".as_slice(), b"b", b"c"];
        let root = content_root(&MockScheme, leaves).unwrap();
        let proof = inclusion_proof(&MockScheme, leaves, 0).unwrap();
        let bogus = leaf(b"not-the-root");
        assert_ne!(root, bogus);
        assert!(!verify_proof(&MockScheme, &bogus, b"a", &proof));
    }

    #[cfg(feature = "parallel")]
    #[test]
    fn parallel_matches_serial() {
        for n in [0usize, 1, 2, 3, 8, 9, 100, 1000] {
            let leaves: Vec<Vec<u8>> = (0..n)
                .map(|i| vec![u8::try_from(i % 256).unwrap(), 3])
                .collect();
            // Root is identical to the serial construction.
            assert_eq!(
                content_root_par(&MockScheme, &leaves),
                content_root(&MockScheme, &leaves),
                "root mismatch at n={n}"
            );
            // Whole cached tree is identical (root + every level).
            assert_eq!(
                MerkleTree::build_par(&MockScheme, &leaves),
                MerkleTree::build(&MockScheme, &leaves),
                "tree mismatch at n={n}"
            );
        }
    }

    #[cfg(feature = "blake3")]
    #[test]
    fn blake3_scheme_works_and_discriminates() {
        // Different leaves ⇒ different roots (non-vacuous).
        let r1 = content_root(&Blake3Scheme, [b"a".as_slice(), b"b"]).unwrap();
        let r2 = content_root(&Blake3Scheme, [b"a".as_slice(), b"c"]).unwrap();
        assert_ne!(r1, r2);
        // Proofs round-trip and reject the wrong leaf under BLAKE3.
        let leaves = [b"a".as_slice(), b"b", b"c", b"d"];
        let root = content_root(&Blake3Scheme, leaves).unwrap();
        let proof = inclusion_proof(&Blake3Scheme, leaves, 2).unwrap();
        assert!(verify_proof(&Blake3Scheme, &root, b"c", &proof));
        assert!(!verify_proof(&Blake3Scheme, &root, b"z", &proof));
    }
}
