<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Research: content-root tree shapes (and their upstream impact)

`fionn_cas::content_root` commits a set of leaves to a single digest. Once a
consumer **stores** that digest (e.g. criol's compaction root), the *tree shape*
becomes a compatibility contract: any change to how leaves are folded changes
every root, silently invalidating stored roots and existing proofs. This note
records the shape we ship, the alternatives, and the resulting decision.

## The shapes

| Shape | Fold rule | Notes |
|---|---|---|
| **Level-by-level, promote-odd** (what fionn ships) | Pair adjacent nodes per level; a lone trailing node is promoted unchanged | Domain-separated (`0x00` leaf / `0x01` node) |
| **RFC 6962 (Certificate Transparency)** | Split at the largest power of two `< n`; recurse | The standardized, widely-analyzed log tree |
| **Duplicate-last (Bitcoin)** | Duplicate a lone node to pair it | Has a known malleability flaw (CVE-2012-2459); rejected |
| **Merkle Mountain Range (MMR)** | Maintain perfect-tree "peaks"; bag peaks for the root | Append-friendly (`O(log n)` push); *different root value* |

## Key finding: our shape **is** RFC 6962

Level-by-level promote-odd and RFC 6962 look different but produce the **same
root**. This is verified empirically, not assumed: the experiment
`content_root_rfc6962` (a from-spec RFC 6962 reference) and the test
`content_root_shape_equals_rfc6962` compare the actual root value for every
`n = 1..=64`, including non-powers-of-two — identical at all sizes.

Consequence: fionn's content root already **is** the Certificate Transparency
Merkle Tree Hash. That is the good outcome — we inherit its properties for free:

- **Security analysis** — CT's second-preimage / collision analysis applies
  directly (we also use the same `0x00`/`0x01` domain separation).
- **Interoperability** — the root matches any RFC 6962 implementation over the
  same leaves; consumers can verify against standard tooling.
- **Future proofs** — CT-style *inclusion* and *consistency* (append-only)
  proofs can be added later **without changing the root**.

## Upstream impact & the decision

Because a stored root freezes the shape, treat it as a stability commitment:

1. **Pin the shape as RFC 6962.** Document it normatively (done here and in the
   crate docs) and keep `content_root_shape_equals_rfc6962` as a regression guard
   so a future refactor cannot silently change the root.
2. **Version by domain tag if it ever must change.** The leaf/node prefixes
   (`0x00`/`0x01`) are a natural place to embed a shape/version tag; a new shape
   would use new tags so old and new roots can never be confused. Not needed now
   (the shape is standard), but the escape hatch is cheap to reserve.
3. **MMR is a *separate* accumulator, not a shape swap.** The append-only variant
   (see E7 in [`span-cas-optimization.md`](./span-cas-optimization.md)) has a
   different root by construction. If streaming compaction is adopted, it should
   be a distinct, separately-named primitive/root — never a silent replacement
   for the batch `content_root`.

**Recommendation:** keep `content_root` as-is (it is already RFC 6962), state that
guarantee normatively, and retain the equivalence test as the guard. No code
change to the shipped root is warranted; the value here is the *pinned guarantee*
and the interop it unlocks for upstream. This is an upstream-impacting decision —
tracked in [`../../KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md).
