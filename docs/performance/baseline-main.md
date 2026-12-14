<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Performance baseline — `main`

Recorded reference numbers for the `span_bench` and `cas_bench` suites, captured
after the byte-span / content-addressing work landed. This is the durable copy of
the criterion baseline named **`main`** (criterion stores it under
`target/criterion/<id>/main/`, which is gitignored — hence this committed table).

**Environment:** WSL2, 32 logical cores; criterion `--warm-up-time 1
--measurement-time 2 --sample-size 20`. Medians. Absolute ns/µs are
hardware-specific; the **ratios** and this table are the regression reference.

## How to diff future changes against this baseline

```sh
cargo install critcmp                      # once (bench-compare needs it)

# Re-create the criterion 'main' baseline on your machine:
cargo bench -p fionn-tape --bench span_bench -- --noplot --save-baseline main
cargo bench -p fionn-cas --features "sha256 blake3 parallel" --bench cas_bench \
  -- --noplot --save-baseline main

# After a change, save another baseline and compare (15% threshold):
cargo bench -p fionn-tape --bench span_bench -- --noplot --save-baseline pr
just bench-compare main pr
```

`content_root_is_rfc6962_at_all_sizes` (a normal `cargo test`) additionally
guards the tree *shape* — see [`../research/content-root-shapes.md`](../research/content-root-shapes.md).

## span_bench (fionn-tape)

| Benchmark | median |
|---|---:|
| `value_span` early/10 · /100 · /1000 | 40.2 ns · 40.4 ns · 40.4 ns |
| `value_span` late/10 · /100 · /1000 | 272 ns · 2.94 µs · 31.9 µs |
| tape parse+resolve early/1000 · late/1000 | 72.8 µs · 75.1 µs |
| big-string `value_span` late 200×256 · 50×4096 | 3.94 µs · 2.91 µs |
| `single_pass_locate` span+tape vs `locate` (1000) | 109 µs → 32.0 µs |
| `batch_locate` individual vs `locate_trie` (16) | 221 µs → 46.8 µs |
| `batch_locate` individual vs `locate_trie` (128) | 2.00 ms → 160 µs |
| repeated_16 rescan vs tape-parse-once | 510 µs vs 123 µs |
| vs libs late/1000: `value_span` / sonic / simd-json / serde | 32.1 / 46.9 / 218 / 341 µs |

## cas_bench (fionn-cas)

| Benchmark | median |
|---|---:|
| `content_root` merkle 1024 · 16384 | 120 µs · 1.93 ms |
| flat SHA-256 1024 · 16384 (baseline for tree cost) | 13.9 µs · 219 µs |
| `inclusion_proof` build 16384 · verify 16384 | 1.95 ms · 0.95 µs |
| repeated 64 proofs 16384: free-fn vs `MerkleTree` cached | 123 ms → 1.72 ms |
| `content_root` 262144: sha256 serial vs `content_root_par` | 30.9 ms → 6.78 ms |
| `content_root` 262144: blake3 serial (option, slower) | 43.5 ms |
| `Mmr` append+root 256 · 2048 vs rebuild-each | 79 µs / 833 µs (vs 3.48 ms / 219 ms) |

## Net gains vs the pre-existing / naive baselines

- Locate a value from a `&str`: **~3× (late) to ~1800× (early)** faster than the
  tape parse path — plus byte offsets that did not exist before.
- Multi-field extraction (`locate_trie`): up to **12.5×**.
- Single-pass `locate` (span + decoded): **~3.4×** over the multi-pass pattern.
- `MerkleTree` cached repeated proofs: **~71×**.
- `content_root_par` at 262k leaves: **~4.6×**.
- `Mmr` streaming append: **~44×–263×** over rebuild-per-append.
- `content_root` verified **≡ RFC 6962 (Certificate Transparency)** — standard,
  interoperable, shape pinned by regression test.
