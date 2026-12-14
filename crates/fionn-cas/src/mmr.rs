// SPDX-License-Identifier: MIT OR Apache-2.0
//! Append-only content-addressed accumulation (Merkle Mountain Range).
//!
//! [`content_root`](crate::content_root) commits a *fixed* leaf set and must be
//! recomputed in full (`O(n)`) whenever the set changes. For **append-only**
//! workloads — a log or evidence stream that only grows — that is `O(n²)` over
//! time. [`Mmr`] instead maintains perfect-tree "peaks": each [`push`](Mmr::push)
//! merges equal-height peaks, so appending is amortized `O(log n)`.
//!
//! The MMR root is a **distinct value** from [`content_root`](crate::content_root)
//! (a different tree shape by construction). It is a separate accumulator for
//! streaming use, not a drop-in replacement for the batch root.

use crate::{HashScheme, leaf_digest, node_digest};

/// An append-only Merkle Mountain Range over opaque byte leaves.
///
/// Generic over the digest `D`; construct leaves/nodes with any [`HashScheme`]
/// whose `Digest` is `D`. Ordering is append order — the crate never sorts.
#[derive(Debug, Clone)]
pub struct Mmr<D> {
    /// `(height, digest)` peaks, lowest position first.
    peaks: Vec<(u32, D)>,
    len: usize,
}

impl<D> Default for Mmr<D> {
    fn default() -> Self {
        Self {
            peaks: Vec::new(),
            len: 0,
        }
    }
}

impl<D: AsRef<[u8]> + Clone> Mmr<D> {
    /// A new, empty range.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of leaves appended so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing has been appended.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Append one leaf, merging equal-height peaks. Amortized `O(log n)`.
    pub fn push<H>(&mut self, scheme: &H, leaf: &[u8])
    where
        H: HashScheme<Digest = D>,
    {
        let mut node = leaf_digest(scheme, leaf);
        let mut height = 0u32;
        while let Some(&(h, _)) = self.peaks.last() {
            if h != height {
                break;
            }
            let Some((_, top)) = self.peaks.pop() else {
                break; // unreachable: `last()` was `Some`.
            };
            node = node_digest(scheme, top.as_ref(), node.as_ref());
            height += 1;
        }
        self.peaks.push((height, node));
        self.len += 1;
    }

    /// The current root — peaks "bagged" right-to-left. `None` if empty.
    #[must_use]
    pub fn root<H>(&self, scheme: &H) -> Option<D>
    where
        H: HashScheme<Digest = D>,
    {
        let mut iter = self.peaks.iter().rev();
        let mut acc = iter.next().map(|(_, d)| d.clone())?;
        for (_, d) in iter {
            acc = node_digest(scheme, d.as_ref(), acc.as_ref());
        }
        Some(acc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn empty_has_no_root() {
        let m: Mmr<[u8; 8]> = Mmr::new();
        assert!(m.root(&Mock).is_none());
        assert!(m.is_empty());
    }

    #[test]
    fn deterministic_and_order_sensitive() {
        let build = |rev: bool| {
            let mut m = Mmr::new();
            let items: Vec<&[u8]> = vec![b"a", b"b", b"c", b"d", b"e"];
            let iter: Box<dyn Iterator<Item = &&[u8]>> = if rev {
                Box::new(items.iter().rev())
            } else {
                Box::new(items.iter())
            };
            for it in iter {
                m.push(&Mock, it);
            }
            m.root(&Mock).unwrap()
        };
        assert_eq!(build(false), build(false), "same order ⇒ same root");
        assert_ne!(build(false), build(true), "order must matter");
    }

    #[test]
    fn root_changes_on_append() {
        let mut m = Mmr::new();
        m.push(&Mock, b"a");
        let r1 = m.root(&Mock).unwrap();
        m.push(&Mock, b"b");
        let r2 = m.root(&Mock).unwrap();
        assert_ne!(r1, r2);
        assert_eq!(m.len(), 2);
    }
}
