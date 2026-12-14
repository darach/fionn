<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Byte-offset spans & content-addressed accumulation

Two small, focused capabilities added for evidence/lineage consumers (e.g.
criol) that need to *locate* and *commit to* JSON values without dragging their
application semantics into fionn. Both are designed around one principle:

> **fionn owns mechanism; the consumer owns policy.**

If an API in these modules mentions evidence, epochs, schemas, tape ids, or
"retention", policy has leaked in. It doesn't — the surfaces speak only in
bytes, paths, and digests.

---

## 1. `fionn_tape::value_span` — byte-offset spans

### Why it exists

`DsonTape::resolve_path` locates a value by its **tape node index**. That index
cannot be turned back into a source byte range, for two independent reasons:

1. The underlying SIMD-JSON tape does **not** retain source byte offsets per
   node.
2. `DsonTape::parse` **mutates its input buffer in place** while decoding escape
   sequences (`\uXXXX` → the decoded character), so even the bytes the tape
   holds are no longer the original source.

So a byte span can only be recovered by scanning the **original** source. Hence
the API is a standalone function over `(json, path)`, matching the stateless
shape of the existing `fionn_extract` / `fionn_content_hash` binding intrinsics:

```rust
pub fn value_span(json: &str, path: &str) -> Result<Option<ByteSpan>>;
pub struct ByteSpan { pub start: usize, pub end: usize }
```

`json[start..end]` is exactly the value's source text (delimiters included for
strings/objects/arrays, surrounding whitespace excluded), and the span always
satisfies `start < end <= json.len()`.

### Design properties

- **Zero hot-path cost.** It is a separate module; it adds no field to
  `DsonTape` and touches none of `parse` / `resolve_path` /
  `extract_value_simd` / serialization. Throughput of the existing tape paths is
  unchanged by construction.
- **Path semantics match `resolve_path`** — both parse the path with
  `fionn_core::parse_simd_ref_into` (dotted fields, `[n]` indices).
- **On-demand only.** Nothing is precomputed at parse time; the scan runs when —
  and only when — you ask for a span.

### `locate` — span + decoded value in one pass

A consumer that needs both a value's byte offsets and its decoded value (e.g. to
record the span *and* hash the value) would otherwise traverse the source 2–3
times (`value_span`, then a tape extract, then another parse for the hash).
`locate` collapses that to one scan:

```rust
pub fn locate(json: &str, path: &str) -> Result<Option<Located<'_>>>;
pub struct Located<'a> { pub span: ByteSpan, pub decoded: Option<Cow<'a, str>> }
```

It returns **both** representations — the raw span (`span.slice(json)`, quotes and
escapes verbatim) and the decoded scalar (`decoded`: a string's unescaped
contents; a number/bool/null token verbatim; `None` for containers). Hashing
stays with the caller (this crate has no crypto dependency), so the caller picks
the basis: source-exact (`span.slice`) or canonical (`decoded`). Measured ~3.4–3.6×
over the multi-pass pattern.

### `locate_trie` — many paths in one walk

`locate_trie(json, &paths)` is the multi-path form: it builds a path trie and does
a single traversal that visits each shared subtree once, so extracting many
(possibly nested) fields from a record is far cheaper than one `locate` per path
(measured 5–14× depending on count). Returns a vec aligned with `paths`.

---

## 2. `fionn_cas` — content-addressed accumulation

### Mechanism vs. policy

"Compaction / retention root" bundles two very different concerns. Splitting
them dissolves the coupling worry:

| Concern | Owner |
|---|---|
| *What* to retain (schema/epoch-driven selection) | consumer |
| *When* to compact; retention windows; replay | consumer |
| Binding: tape ids, epochs, proof composition | consumer |
| The *meaning* of a leaf | consumer |
| Deterministic content-addressing of opaque bytes | **fionn** |
| Combining ordered leaves into one root + inclusion proofs | **fionn** |

`fionn_cas` owns only the bottom two rows, and does so **without ever learning
what a leaf means**.

### Canonical shape

- Leaf digest: `H(0x00 ‖ leaf_bytes)`
- Interior node: `H(0x01 ‖ left ‖ right)`
- Built level by level, left to right; an odd trailing node is **promoted**
  unchanged (never duplicated — duplication is the classic Merkle malleability
  bug, CVE-2012-2459 style).
- Single leaf ⇒ root is its leaf digest; empty ⇒ no root (`None`).

The distinct leaf/interior domain prefixes (RFC 6962 style) are the one piece of
cryptographic hygiene worth centralizing so consumers can't foot-gun a
second-preimage attack.

**The root is exactly the RFC 6962 (Certificate Transparency) Merkle Tree Hash.**
Level-by-level promote-odd and RFC 6962's largest-power-of-two split produce the
*same root value* — verified for `n = 1..=64` (test
`content_root_shape_equals_rfc6962`). So the shape inherits CT's security analysis
and interoperability, and can gain CT inclusion/consistency proofs later without
changing the root. Since a root may be stored upstream, this shape is a pinned
compatibility commitment — see
[`docs/research/content-root-shapes.md`](../research/content-root-shapes.md).

### Generic over the hash; pure by default

```rust
pub trait HashScheme { type Digest; fn hash(&self, parts: &[&[u8]]) -> Self::Digest; }
pub fn content_root<H, L, I>(scheme: &H, leaves: I) -> Option<H::Digest>;
pub fn inclusion_proof<H, L, I>(scheme: &H, leaves: I, index: usize) -> Option<InclusionProof<..>>;
pub fn verify_proof<H, L>(scheme: &H, root: &H::Digest, leaf: L, proof: &InclusionProof<..>) -> bool;
pub struct MerkleTree<D> { /* cached levels: O(log n) repeated proofs */ }
```

The crate picks **no** algorithm and carries **no cryptographic dependency by
default**. Optional, off-by-default features add convenience schemes and
parallelism:

| Feature | Adds | Default |
|---|---|---|
| `sha256` | `Sha256Scheme` (`sha2`) | off |
| `blake3` | `Blake3Scheme` (`blake3`) | off |
| `parallel` | `content_root_par`, `MerkleTree::build_par` (`rayon`) | off |

The consumer therefore controls **leaf selection, ordering, the hash algorithm,
and all binding** — everything policy — while reusing one canonical,
second-preimage-safe accumulator.

### `Mmr` — append-only accumulator

For **append-only / streaming** workloads (a growing evidence log), rebuilding
`content_root` per append is `O(n²)` over time. `fionn_cas::Mmr` is a Merkle
Mountain Range: `push` merges equal-height peaks in amortized `O(log n)`
(measured 44–262× over rebuild-each-append). Its root is a *distinct value* from
`content_root` (a different tree shape) — a separate accumulator for streaming,
never a silent swap for the batch root.

### What the consumer composes on top

```text
leaves = schema_filtered_paths.sorted().map(|p| content_hash(json, p))  // selection + order
root   = content_root(scheme, leaves)                                    // fionn (mechanism)
CompactionRoot { tape_id, content_hash, root_hash: root } + epoch binding // consumer (policy)
```

---

## Performance & experiments

Benchmark results and the optimization experiment log live in:

- [`docs/performance/span-and-cas.md`](../performance/span-and-cas.md) — results
  and cross-library comparison.
- [`docs/research/span-cas-optimization.md`](../research/span-cas-optimization.md)
  — what was tried, accepted, and rejected (and why), plus the roadmap.
