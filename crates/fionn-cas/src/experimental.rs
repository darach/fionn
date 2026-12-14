// SPDX-License-Identifier: MIT OR Apache-2.0
//! Experimental, off-by-default prototype (feature `experimental`).
//!
//! **Parked — not a stable API and not a current integration candidate.** Holds
//! only the batch-multiproof prototype ([`MerkleTree::multiproof`] /
//! [`verify_multiproof`]), which was evaluated and **skipped (no ROI at this
//! time)**: the verify-compute win is marginal/negative and the only real benefit
//! is proof *size*, which is not a current need. Kept for reference; see
//! `docs/research/span-cas-optimization.md` (E8).
//!
//! (The append-only MMR and the RFC 6962 shape guard graduated out of here into
//! the stable `mmr` module and the crate's regression tests, respectively.)
//!
//! Prototype code: clippy pedantic/nursery relaxed here; correctness is covered
//! by the tests below.
#![allow(clippy::pedantic, clippy::nursery)]

use std::collections::{BTreeMap, BTreeSet};

use crate::{HashScheme, MerkleTree, leaf_digest, node_digest};

/// A batch inclusion proof for several leaves under one root.
///
/// Carries only the interior/sibling digests the verifier is missing; nodes
/// derivable from the proven leaves (or shared between them) are omitted.
#[derive(Debug, Clone)]
pub struct MultiProof<D> {
    /// `(level, index, digest)` sibling nodes, bottom-up.
    pub nodes: Vec<(usize, usize, D)>,
    /// Leaf count of the source tree (needed to reconstruct level shapes).
    pub leaf_count: usize,
}

impl<D> MultiProof<D> {
    /// Number of sibling nodes carried (the size metric to compare against the
    /// summed step count of N single proofs).
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
}

impl<D: Clone> MerkleTree<D> {
    /// Build a multiproof for `indices` (order-independent, deduplicated).
    /// Returns `None` if any index is out of range.
    #[must_use]
    pub fn multiproof(&self, indices: &[usize]) -> Option<MultiProof<D>> {
        let leaf_count = self.leaf_count();
        if indices.iter().any(|&i| i >= leaf_count) {
            return None;
        }
        let mut known: BTreeSet<usize> = indices.iter().copied().collect();
        let mut nodes = Vec::new();
        let mut len = leaf_count;
        let mut level = 0usize;
        while len > 1 {
            for &idx in &known {
                let sib = idx ^ 1;
                // A present sibling that isn't itself proven must be supplied;
                // a missing sibling (odd promoted node) needs nothing.
                if sib < len && !known.contains(&sib) {
                    nodes.push((level, sib, self.levels[level][sib].clone()));
                }
            }
            known = known.iter().map(|&i| i / 2).collect();
            len = len.div_ceil(2);
            level += 1;
        }
        Some(MultiProof { nodes, leaf_count })
    }
}

/// Verify a [`MultiProof`]: recompute the root from `(index, leaf)` pairs plus the
/// proof's siblings and compare to `root`.
#[must_use]
pub fn verify_multiproof<H, L>(
    scheme: &H,
    root: &H::Digest,
    leaves: &[(usize, L)],
    proof: &MultiProof<H::Digest>,
) -> bool
where
    H: HashScheme,
    L: AsRef<[u8]>,
{
    let mut known: BTreeMap<usize, H::Digest> = leaves
        .iter()
        .map(|(i, l)| (*i, leaf_digest(scheme, l.as_ref())))
        .collect();
    let mut len = proof.leaf_count;
    let mut level = 0usize;
    while len > 1 {
        for (l, idx, d) in &proof.nodes {
            if *l == level {
                known.insert(*idx, d.clone());
            }
        }
        let mut parents: BTreeMap<usize, H::Digest> = BTreeMap::new();
        for &idx in known.keys() {
            let p = idx / 2;
            if parents.contains_key(&p) {
                continue;
            }
            let left_idx = p * 2;
            let right_idx = p * 2 + 1;
            let Some(left) = known.get(&left_idx) else {
                return false;
            };
            let parent = if right_idx < len {
                let Some(right) = known.get(&right_idx) else {
                    return false;
                };
                node_digest(scheme, left.as_ref(), right.as_ref())
            } else {
                left.clone()
            };
            parents.insert(p, parent);
        }
        known = parents;
        len = len.div_ceil(2);
        level += 1;
    }
    known.get(&0) == Some(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content_root;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    struct Mock;
    impl HashScheme for Mock {
        type Digest = [u8; 8];
        fn hash(&self, parts: &[&[u8]]) -> [u8; 8] {
            let mut h = DefaultHasher::new();
            for p in parts {
                p.hash(&mut h);
            }
            h.finish().to_le_bytes()
        }
    }

    fn leaves(n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| vec![u8::try_from(i % 251).unwrap(), 9])
            .collect()
    }

    #[test]
    fn multiproof_verifies_and_is_non_vacuous() {
        for n in [2usize, 3, 5, 8, 9, 33, 100] {
            let ls = leaves(n);
            let tree = MerkleTree::build(&Mock, &ls).unwrap();
            let root = content_root(&Mock, &ls).unwrap();
            assert_eq!(tree.root(), &root);

            let idx: Vec<usize> = (0..n).step_by(3).collect();
            let mp = tree.multiproof(&idx).unwrap();
            let provided: Vec<(usize, &[u8])> =
                idx.iter().map(|&i| (i, ls[i].as_slice())).collect();
            assert!(verify_multiproof(&Mock, &root, &provided, &mp), "n={n}");

            let mut bad = provided.clone();
            bad[0].1 = b"nope";
            assert!(
                !verify_multiproof(&Mock, &root, &bad, &mp),
                "tamper leaf n={n}"
            );

            let wrong = leaf_digest(&Mock, b"not-root");
            assert!(
                !verify_multiproof(&Mock, &wrong, &provided, &mp),
                "wrong root n={n}"
            );
        }
    }

    #[test]
    fn multiproof_smaller_than_individual_proofs() {
        let ls = leaves(256);
        let tree = MerkleTree::build(&Mock, &ls).unwrap();
        let idx: Vec<usize> = (0..256).step_by(2).collect();
        let mp = tree.multiproof(&idx).unwrap();
        let individual: usize = idx
            .iter()
            .map(|&i| tree.proof(i).unwrap().steps.len())
            .sum();
        assert!(
            mp.node_count() < individual,
            "multiproof {} should be < summed single proofs {}",
            mp.node_count(),
            individual
        );
    }

    #[test]
    fn multiproof_rejects_out_of_range() {
        let ls = leaves(4);
        let tree = MerkleTree::build(&Mock, &ls).unwrap();
        assert!(tree.multiproof(&[0, 4]).is_none());
    }
}
