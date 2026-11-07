<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Research: optimizing spans & content-addressed accumulation

An experiment log for `fionn_tape::value_span` and `fionn_cas` — what was tried,
what was **accepted**, what was **rejected**, and the roadmap. Every change was
gated on measured, reproducible criterion deltas (see
[`docs/performance/span-and-cas.md`](../performance/span-and-cas.md)); nothing
was accepted on intuition.

Method: capture a `--save-baseline`, change one thing, re-run with `--baseline`,
keep only wins that don't regress any case.

---

## Accepted

### E1 — memchr hybrid string scan (`value_span`)

**Hypothesis:** string *contents* are the largest non-structural runs in JSON, so
SIMD-jumping to the next quote/backslash should beat a byte loop.

**First attempt (rejected form):** pure `memchr2`. Big-string cases improved
**−80% to −97%**, but the small-object doc **regressed +11%** (late/100,
late/1000) — memchr's setup cost loses to a byte loop on tiny (`"a"`, `"valI"`)
strings.

**Accepted form:** hybrid — a 16-byte inline window first (covers the many tiny
keys/values at byte-loop speed), `memchr2` only for the long tail. Result:
**every** case improved, zero regressions (small-object −14–18%, big-string
−87–97%). Committed.

### E5 — single-pass `locate` (span + decoded value)

**Hypothesis:** a consumer that needs both a value's byte offsets and its decoded
value (to hash) currently makes 2–3 traversals of the same `(json, path)` —
`value_span` (span), plus a tape parse/resolve/extract (decoded value), plus
another parse inside a content-hash. One scan should yield both.

**Result:** `locate` returns `{ span, decoded }` from a single scan. Measured vs.
the 2-pass `value_span` + tape-extract pattern: **~3.4–3.6× faster** (100 fields
10.3 µs → 2.87 µs; 1000 fields 107.5 µs → 31.5 µs) — and the real consumer's
third pass (content hash) makes the true saving larger. Returns **both** the raw
span and the decoded scalar so the caller chooses its hash basis (canonical vs
source-exact); hashing stays consumer-side (no crypto dep). Committed.

### E2 — rayon-parallel `content_root` / `MerkleTree::build` (`parallel` feature)

**First attempt (rejected form):** parallelize every level. Catastrophic on small
inputs — **~80× slower** at 1024 leaves, still ~4× slower at 16k — because each
tiny fold level re-enters the rayon pool.

**Accepted form:** a `PARALLEL_THRESHOLD` (65 536 nodes). Levels below it fold
serially, so `content_root_par` is **never slower than serial** (parity at 1k and
16k) and wins **~4.1×** at 262k leaves. Off by default; only pays for very large
trees. Committed.

---

## Rejected / deferred

### E3 — BLAKE3 as the default hash

**Result:** `Blake3Scheme` is **slower** than `Sha256Scheme` for this workload —
~171 µs vs ~124 µs at 1024 leaves, ~44 ms vs ~32 ms at 262k. Root cause: leaves
are tiny (32 B) and the box has SHA-NI, so SHA-256's single-block path beats
BLAKE3's per-hash setup; BLAKE3's tree/SIMD advantages need large inputs.

**Disposition:** kept as an **opt-in** feature (valuable for large leaves or
non-SHA-NI targets) but **not** the default, and not recommended for tiny-leaf
workloads. Not a regression to anything; simply not a win here.

### E4 — multi-lane SIMD SHA-256 (hash 4/8/16 leaves at once)

Deferred. Potentially the biggest leaf-level win, but needs a custom
implementation (the `sha2` crate exposes no multi-lane API). High effort; revisit
only if a leaf-hashing bottleneck is demonstrated at scale.

---

## Prototyped experiments (feature `experimental`, awaiting an integration decision)

Prototyped **non-destructively** behind an off-by-default `experimental` feature
(no change to the stable API, default builds, or existing code paths). Each has
correctness tests and a benchmark. **Integration is a separate decision** — these
are measured candidates, not shipped API. Numbers from the same 32-core box.

### E6 — multi-path batch locate — **strong, recommend**

`fionn_tape::locate_many_fields(json, &fields)` — one object scan for many
top-level fields vs. one `locate` per field (each rescans from the top).

| Fields (of 1000) | individual `locate` | `locate_many_fields` | Speedup |
|---:|---:|---:|---:|
| 8 | 122 µs | 38 µs | 3.2× |
| 64 | 1.08 ms | 115 µs | 9.4× |

Scales with field count. Prototype is depth-1 (top-level fields — the
record-extraction case); arbitrary-depth multi-path would need a path trie
(further work). Clear value for consumers extracting several fields per record.

### E7 — append-only Merkle (MMR) — **PROMOTED to stable**

Now `fionn_cas::Mmr` (stable API). `push` is amortized `O(log n)`; root-after-each
vs. a full `content_root` rebuild per append:

| Appends | rebuild-each | MMR `push`+`root` | Speedup |
|---:|---:|---:|---:|
| 256 | 3.56 ms | 80 µs | 44× |
| 2048 | 221 ms | 844 µs | **262×** |

The rebuild path is `O(n²)` over a growing set; MMR is `O(n log n)`. Directly
serves streaming compaction-over-time. Note: the MMR root has a *different shape*
than `content_root` (it's a distinct accumulator, not a drop-in for the batch
root) — integrating it means adding a type, not changing the existing one.

### E9 — path trie: arbitrary-depth multi-path locate — **PROMOTED to stable**

Now `fionn_tape::locate_trie` (stable API). Generalizes E6 beyond depth-1: nested
paths (`a.b.c`) and array indices (`xs[2]`), resolved in one walk that shares
common prefixes via a path trie.

| Nested paths (of 1000-field doc) | individual `locate` | `locate_trie` | Speedup |
|---:|---:|---:|---:|
| 16 (8 records × 2 sub-fields) | 262 µs | 51.8 µs | 5.1× |
| 128 (64 records × 2) | 2.33 ms | 165 µs | 14.1× |

Scales *better* than the depth-1 batch (E6) because nested paths sharing a record
object traverse it once. Supersedes E6 as the general primitive (E6 remains the
simpler depth-1 special case). Verified equal to per-path `locate` for nested,
array, shared-prefix, duplicate, and absent paths.

### E10 — content-root shape ≡ RFC 6962 (Certificate Transparency) — **verified; upstream-positive**

Our `content_root` folds level-by-level with promote-odd; RFC 6962 (CT) splits at
the largest power of two below `n`. An experiment
(`content_root_rfc6962` + `content_root_shape_equals_rfc6962`) checks the actual
root **value** across `n = 1..=64`, including non-powers-of-two: they are
**identical** at every size. So fionn's content root *is* the CT Merkle Tree Hash
— it inherits CT's security analysis and interoperates with CT tooling, and can
gain CT-style inclusion/consistency proofs without changing the root. The check is
now a **stable, always-on regression guard** (`content_root_is_rfc6962_at_all_sizes`,
runs on every `cargo test`) so the shape cannot silently change. Because a root may
be stored upstream, this shape is a pinned compatibility commitment — see
[`content-root-shapes.md`](./content-root-shapes.md).

### E8 — batch multiproofs — **SKIPPED (no return on value at this time)**

`MerkleTree::multiproof` + `verify_multiproof` were prototyped, but the verify
compute win is marginal and workload-dependent (tree of 4096: **slower** at 16
proven leaves — 15.2 µs vs 13.5 µs; only ~10% faster at 256). The sole real
benefit is proof *size* (shared interior nodes), which only matters if proof
transmission is a constraint — not a current need. **Decision: not pursued
further and not a candidate for integration now.** The prototype is left in place
(behind `experimental`) for reference; no further investment.

### E4 — multi-lane SIMD SHA-256 — not attempted

Deferred: the `sha2` crate exposes no multi-lane API, so this needs a custom SIMD
implementation (high effort). Revisit only if a leaf-hashing bottleneck is shown
at scale.

---

Status after the integration decision:

- **E9 (path trie)** — **promoted** to `fionn_tape::locate_trie` (supersedes E6).
- **E7 (MMR append-only)** — **promoted** to `fionn_cas::Mmr`.
- **E10 (shape ≡ RFC 6962)** — **pinned** with an always-on regression guard; no
  code change to the root. See [`content-root-shapes.md`](./content-root-shapes.md).
- **E8 (multiproofs)** — **skipped**, parked behind `--features experimental`.
- **E4 (multi-lane SHA-256)** — unbuilt.

Cross-repo adoption of shipped primitives is tracked in
[`KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md) (`XREPO-01`).

## Regression protection

The `span_bench` and `cas_bench` benches are wired into `just bench-ci`. Use
`just bench-baseline <name>` and `just bench-compare <base> <cur>` (critcmp,
15% threshold) to gate future changes — the "don't introduce perf issues"
constraint made durable.
