// SPDX-License-Identifier: MIT OR Apache-2.0
// Benchmarks: missing_docs - criterion_group! macro generates undocumentable code
#![allow(missing_docs)]
// Benchmarks: clippy lints relaxed for benchmark code (not production)
#![allow(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(unexpected_cfgs)]
//! Benchmarks for `fionn_cas` content-addressed accumulation.
//!
//! Leaves model criol's real use case: 32-byte content hashes. Comparisons:
//!  * `content_root` (domain-separated Merkle) vs. a flat SHA-256 over the leaf
//!    concatenation (a single digest, no tree, no inclusion proofs) — shows the
//!    cost of the tree structure that buys verifiable inclusion.
//!  * `inclusion_proof` build and `verify_proof` cost across tree sizes.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

use fionn_cas::{MerkleTree, Sha256Scheme, content_root, inclusion_proof, verify_proof};
use sha2::{Digest, Sha256};

/// Deterministic 32-byte leaves (stand-in for content hashes).
fn make_leaves(n: usize) -> Vec<[u8; 32]> {
    (0..n)
        .map(|i| {
            let mut h = Sha256::new();
            h.update((i as u64).to_le_bytes());
            h.finalize().into()
        })
        .collect()
}

fn root_construction(c: &mut Criterion) {
    let mut group = c.benchmark_group("content_root");
    for &n in &[8usize, 64, 1024, 16384] {
        let leaves = make_leaves(n);
        group.throughput(Throughput::Elements(n as u64));

        group.bench_with_input(BenchmarkId::new("merkle", n), &leaves, |b, leaves| {
            b.iter(|| black_box(content_root(&Sha256Scheme, black_box(leaves)).unwrap()));
        });

        // Baseline: single SHA-256 over the concatenation — no tree, no proofs.
        group.bench_with_input(BenchmarkId::new("flat_sha256", n), &leaves, |b, leaves| {
            b.iter(|| {
                let mut h = Sha256::new();
                for leaf in black_box(leaves) {
                    h.update(leaf);
                }
                black_box(h.finalize())
            });
        });
    }
    group.finish();
}

fn proofs(c: &mut Criterion) {
    let mut group = c.benchmark_group("inclusion_proof");
    for &n in &[64usize, 1024, 16384] {
        let leaves = make_leaves(n);
        let root = content_root(&Sha256Scheme, &leaves).unwrap();
        let mid = n / 2;
        group.throughput(Throughput::Elements(1));

        group.bench_with_input(BenchmarkId::new("build", n), &leaves, |b, leaves| {
            b.iter(|| black_box(inclusion_proof(&Sha256Scheme, black_box(leaves), mid).unwrap()));
        });

        let proof = inclusion_proof(&Sha256Scheme, &leaves, mid).unwrap();
        group.bench_with_input(BenchmarkId::new("verify", n), &proof, |b, proof| {
            b.iter(|| {
                black_box(verify_proof(
                    &Sha256Scheme,
                    black_box(&root),
                    black_box(&leaves[mid]),
                    black_box(proof),
                ))
            });
        });
    }
    group.finish();
}

/// Drawing many proofs from one leaf set: the free `inclusion_proof` rebuilds
/// the tree per call (`O(n)`), whereas a cached `MerkleTree` builds once then
/// answers each proof in `O(log n)`.
fn repeated_proofs(c: &mut Criterion) {
    let mut group = c.benchmark_group("repeated_proofs_64");
    for &n in &[1024usize, 16384] {
        let leaves = make_leaves(n);
        let indices: Vec<usize> = (0..64).map(|k| (k * n) / 64).collect();
        group.throughput(Throughput::Elements(indices.len() as u64));

        group.bench_with_input(
            BenchmarkId::new("free_fn_rebuilds", n),
            &leaves,
            |b, leaves| {
                b.iter(|| {
                    for &i in &indices {
                        black_box(inclusion_proof(&Sha256Scheme, black_box(leaves), i).unwrap());
                    }
                });
            },
        );

        group.bench_with_input(BenchmarkId::new("cached_tree", n), &leaves, |b, leaves| {
            b.iter(|| {
                let tree = MerkleTree::build(&Sha256Scheme, black_box(leaves)).unwrap();
                for &i in &indices {
                    black_box(tree.proof(i).unwrap());
                }
            });
        });
    }
    group.finish();
}

/// Hash-scheme and parallelism comparison for `content_root`. The blake3 /
/// parallel arms only run when their features are enabled
/// (`--features "sha256 blake3 parallel"`).
fn scheme_and_parallel(c: &mut Criterion) {
    let mut group = c.benchmark_group("scheme_and_parallel");
    for &n in &[1024usize, 16384, 262_144] {
        let leaves = make_leaves(n);
        group.throughput(Throughput::Elements(n as u64));

        group.bench_with_input(BenchmarkId::new("sha256_serial", n), &leaves, |b, l| {
            b.iter(|| black_box(content_root(&Sha256Scheme, black_box(l)).unwrap()));
        });

        #[cfg(feature = "blake3")]
        group.bench_with_input(BenchmarkId::new("blake3_serial", n), &leaves, |b, l| {
            b.iter(|| black_box(content_root(&fionn_cas::Blake3Scheme, black_box(l)).unwrap()));
        });

        #[cfg(feature = "parallel")]
        group.bench_with_input(BenchmarkId::new("sha256_parallel", n), &leaves, |b, l| {
            b.iter(|| black_box(fionn_cas::content_root_par(&Sha256Scheme, black_box(l)).unwrap()));
        });

        #[cfg(all(feature = "blake3", feature = "parallel"))]
        group.bench_with_input(BenchmarkId::new("blake3_parallel", n), &leaves, |b, l| {
            b.iter(|| {
                black_box(
                    fionn_cas::content_root_par(&fionn_cas::Blake3Scheme, black_box(l)).unwrap(),
                )
            });
        });
    }
    group.finish();
}

/// EXPERIMENT: batch multiproof verify vs. K individual proof verifies.
#[cfg(feature = "experimental")]
fn experimental_multiproof(c: &mut Criterion) {
    use fionn_cas::experimental::verify_multiproof;
    let mut group = c.benchmark_group("exp_multiproof_verify");
    let n = 4096usize;
    let leaves = make_leaves(n);
    let tree = MerkleTree::build(&Sha256Scheme, &leaves).unwrap();
    let root = *tree.root();
    for &k in &[16usize, 256] {
        let idx: Vec<usize> = (0..k).map(|j| (j * n) / k).collect();
        let provided: Vec<(usize, [u8; 32])> = idx.iter().map(|&i| (i, leaves[i])).collect();
        let mp = tree.multiproof(&idx).unwrap();
        let single: Vec<(usize, _)> = idx.iter().map(|&i| (i, tree.proof(i).unwrap())).collect();
        group.throughput(Throughput::Elements(k as u64));

        group.bench_with_input(BenchmarkId::new("individual", k), &single, |b, single| {
            b.iter(|| {
                for (i, pr) in single {
                    black_box(verify_proof(
                        &Sha256Scheme,
                        black_box(&root),
                        &leaves[*i],
                        pr,
                    ));
                }
            });
        });
        group.bench_with_input(BenchmarkId::new("multiproof", k), &mp, |b, mp| {
            b.iter(|| {
                black_box(verify_multiproof(
                    &Sha256Scheme,
                    black_box(&root),
                    black_box(&provided),
                    mp,
                ))
            });
        });
    }
    group.finish();
}

/// Append-only MMR (root after each push) vs. full rebuild per append.
fn append_root(c: &mut Criterion) {
    use fionn_cas::Mmr;
    let mut group = c.benchmark_group("append_root");
    for &m in &[256usize, 2048] {
        let leaves = make_leaves(m);
        group.throughput(Throughput::Elements(m as u64));

        group.bench_with_input(BenchmarkId::new("rebuild_each", m), &leaves, |b, leaves| {
            b.iter(|| {
                let mut acc: Vec<[u8; 32]> = Vec::new();
                for l in leaves {
                    acc.push(*l);
                    black_box(content_root(&Sha256Scheme, &acc).unwrap());
                }
            });
        });
        group.bench_with_input(BenchmarkId::new("mmr_push", m), &leaves, |b, leaves| {
            b.iter(|| {
                let mut mmr: Mmr<[u8; 32]> = Mmr::new();
                for l in leaves {
                    mmr.push(&Sha256Scheme, l);
                    black_box(mmr.root(&Sha256Scheme));
                }
            });
        });
    }
    group.finish();
}

#[cfg(feature = "experimental")]
fn experimental_all(c: &mut Criterion) {
    experimental_multiproof(c);
}

#[cfg(not(feature = "experimental"))]
fn experimental_all(_c: &mut Criterion) {}

criterion_group!(
    benches,
    root_construction,
    proofs,
    repeated_proofs,
    scheme_and_parallel,
    append_root,
    experimental_all
);
criterion_main!(benches);
