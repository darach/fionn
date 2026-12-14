<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Performance: byte-offset spans & content-addressed accumulation

Benchmarks for `fionn_tape::value_span` and `fionn_cas`. Design rationale is in
[`docs/architecture/content-addressing.md`](../architecture/content-addressing.md);
the experiment log (what was tried/accepted/rejected) is in
[`docs/research/span-cas-optimization.md`](../research/span-cas-optimization.md).

Reproduce:

```sh
cargo bench -p fionn-tape --bench span_bench
cargo bench -p fionn-cas --features "sha256 blake3 parallel" --bench cas_bench
```

Recorded reference numbers and the diff workflow live in
[`baseline-main.md`](./baseline-main.md) (criterion baseline `main`).

> Numbers below are from a WSL2 dev box (32 logical cores), criterion with
> reduced sampling. **Ratios are the signal, not absolute ns**; rerun locally
> for your hardware.

---

## `value_span`

### vs. the existing tape path (one-shot, from a `&str`)

Locate a value at a path starting from a JSON string. "early" = first field,
"late" = last field (forces a full traversal).

| Doc (fields) | Target | `value_span` | `parse`+`resolve`+`extract` | Speedup |
|---|---|---:|---:|---:|
| 100 | early | ~41 ns | ~9.9 µs | ~240× |
| 1000 | early | ~41 ns | ~90 µs | ~2000× |
| 1000 | late | ~31 µs | ~92 µs | ~3× |

`value_span` short-circuits on early hits (≈constant ~41 ns regardless of doc
size) and still beats building the full tape ~3× on a worst-case last-field hit,
because it does a single scan with no tape allocation.

### Where the tape wins — repeated lookups (16 lookups, 1000-field doc)

| Approach | Time |
|---|---:|
| `value_span` × 16 (rescans) | ~650 µs |
| `parse` once + `resolve_path` × 16 | ~164 µs |

Guidance: `value_span` for one-shot / few lookups; parse a `DsonTape` once and
reuse it for many lookups on the same document.

### Single-pass `locate` vs. multi-pass extraction

A consumer needing both a value's byte offsets *and* its decoded value (to hash)
otherwise makes 2–3 passes: `value_span` + a tape parse/resolve/extract (+ a
further parse for the content hash). `locate` returns `{ span, decoded }` in one
scan.

| Doc (fields) | `value_span` + tape extract (2 passes) | `locate` (1 pass) | Speedup |
|---|---:|---:|---:|
| 100 | 10.3 µs | 2.87 µs | ~3.6× |
| 1000 | 107.5 µs | 31.5 µs | ~3.4× |

The real per-span saving is larger, since a content hash adds a third pass in the
multi-pass form. `locate` returns **both** the raw span and the decoded scalar,
so the caller hashes whichever basis it wants (canonical vs source-exact) with no
crypto dependency in fionn.

### Cross-library one-shot locate (same job, from a `&str`)

| Doc | Target | fionn `value_span` | sonic-rs `get` | simd-json DOM | serde_json DOM |
|---|---|---:|---:|---:|---:|
| 1000 | early | ~41 ns | ~39 ns | ~275 µs | ~432 µs |
| 1000 | late | ~32 µs | ~61 µs | ~371 µs | ~660 µs |

`value_span` and sonic-rs are the same class (lazy, no DOM), ~700–8000× faster
than materializing a DOM for a single lookup. `value_span` additionally returns
the **byte range** — something neither sonic-rs (lazy value) nor the DOM
libraries (parsed node) provide.

### SIMD structural scan (memchr) — accepted experiment

Hybrid `memchr2` string scanning (short inline window + SIMD long tail) vs. the
original byte-loop, same benchmark:

| Case | byte-loop | memchr hybrid | Δ |
|---|---:|---:|---:|
| small-object late/1000 | 36.7 µs | 31.4 µs | −14% |
| big-string late/200×256 | 30.8 µs | 3.86 µs | **−87%** |
| big-string late/50×4096 | 95.7 µs | 2.64 µs | **−97% (36×)** |

Improvement across every case, no regressions (the inline window avoids memchr's
setup cost on tiny strings; SIMD handles the long tails).

---

## `fionn_cas`

### Merkle root vs. a flat digest (32-byte leaves, SHA-256)

| Leaves | `content_root` (Merkle) | flat SHA-256 | Overhead |
|---:|---:|---:|---:|
| 1024 | ~143 µs | ~18.5 µs | ~7.7× |
| 16384 | ~2.5 ms | ~312 µs | ~8× |

The ~7–8× is the price of the tree structure — and it is what buys verifiable
inclusion proofs (a flat digest cannot prove a single leaf).

### Proofs

| Leaves | `inclusion_proof` build | `verify_proof` |
|---:|---:|---:|
| 1024 | ~143 µs (O(n)) | ~0.8 µs (O(log n)) |
| 16384 | ~2.3 ms (O(n)) | ~1.1 µs (O(log n)) |

`inclusion_proof` rebuilds the tree per call. For many proofs from one leaf set,
build a `MerkleTree` once (O(log n) per proof):

| Leaves | 64× `inclusion_proof` | build `MerkleTree` + 64× `proof` | Speedup |
|---:|---:|---:|---:|
| 1024 | ~9.2 ms | ~133 µs | **69×** |
| 16384 | ~149 ms | ~2.15 ms | **69×** |

### Hash scheme & parallelism (`--features "sha256 blake3 parallel"`)

`content_root`, 32-byte leaves:

| Leaves | sha256 serial | blake3 serial | sha256 parallel |
|---:|---:|---:|---:|
| 1024 | ~124 µs | ~171 µs | ~123 µs (parity) |
| 16384 | ~2.0 ms | ~2.7 ms | ~2.0 ms (parity) |
| 262144 | ~32 ms | ~44 ms | **~7.7 ms (~4.1×)** |

Findings:

- **Parallelism is threshold-gated** (only levels ≥ 65 536 nodes run on rayon).
  Below that it falls back to serial, so `content_root_par` is never slower than
  `content_root`; the win (~4×) appears only for very large trees
  (hundred-thousands of leaves). Naive full-parallel was ~80× *slower* at 1024
  leaves — see the experiment log.
- **BLAKE3 is slower than SHA-256 here.** For tiny 32-byte leaves on SHA-NI
  hardware, SHA-256's per-block speed wins; `Blake3Scheme` remains available for
  large leaves or non-SHA-NI targets, but is not the default recommendation.

For criol-scale workloads (tens–hundreds of evidence spans) all of this is
sub-millisecond; serial SHA-256 is the right default.
