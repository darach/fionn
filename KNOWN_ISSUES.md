# Known Issues

Tracked constraints for fionn. This file also records **out-of-repo / cross-repo
work** that fionn itself does not perform — fionn ships primitives; downstream
projects wire and adopt them. Those items are logged here as handoffs, not done
in this repo.

In-repo optimization ideas (things fionn *could* do next) live in the roadmap:
[`docs/research/span-cas-optimization.md`](./docs/research/span-cas-optimization.md).

---

## BOWIE pick-up list — shipped fionn primitives awaiting a Bowie intrinsic

**For the bowie team.** Everything below is **shipped and tested in fionn today**;
each needs a Bowie intrinsic before it is callable from `.bowie`. This is the
authoritative checklist — the `XREPO-*` records further down carry the detail.

**Shared fix-sites** (mirror the existing `fionn_extract`/`fionn_span`/
`fionn_content_root` intrinsics, which already work): marshalling in
`bowie/crates/fionn-bind/src/lib.rs`; interp arm `src/runtime/interpreter.rs`;
JIT arm `src/compiler/runtime.rs`; LLVM routing `src/compiler/llvm_codegen.rs`;
AOT C-ABI `bowie/crates/bowie-net-capi/src/lib.rs` + `src/cli/build.rs`; stdlib
declaration `std/serialise/tape.bowie` (or `std/crypto` for signatures). **Wire
all three runtimes (interp/JIT/AOT) — see FIONN-BIND-02 below, where an AOT-only
registration caused a parity failure.**

| Priority | fionn primitive (crate::item) | Suggested Bowie intrinsic | Why bowie needs it | Ref |
|---|---|---|---|---|
| **HIGH** | `fionn_sig::Ed25519Scheme` (feat `ed25519`) + `SignatureScheme` | `fionn_sign(root_hex, secret_key_hex) -> hex` / `fionn_verify_sig(root_hex, sig_hex, public_key_hex) -> Bool` | Non-repudiation of the compaction root (criol FIONN-BIND-06); today lineage is tamper-evident only | XREPO-04 |
| MED | `fionn_tape::locate(json, path) -> Located{span, decoded}` | `fionn_locate` (return span + decoded value together) | One pass replaces the `fionn_span` + `fionn_extract` (+ hash-input) triple — ~3× on the per-span bind path | XREPO-05 |
| MED | `fionn_cas::Mmr` (append-only) | `fionn_mmr_new` / `fionn_mmr_push` / `fionn_mmr_root` (or a handle-based actor) | Streaming compaction-over-time: O(log n) append vs O(n) rebuild-per-append (44–263× measured). **Distinct root shape — expose as its own intrinsic, never a swap for `content_root`** | XREPO-05 |
| LOW | `fionn_tape::locate_trie(json, &paths) -> [Located]` | `fionn_locate_many` (batch, one walk) | Extract many/nested fields in one traversal (5–14× vs per-path) | XREPO-05 |
| LOW | `fionn_cas::content_root_par` (feat `parallel`) / `Blake3Scheme` (feat `blake3`) | optional flags on the `content_root` intrinsic | Scale options for very large trees; not needed at criol scale | XREPO-05 |

**Already exposed & in production** (no action — recorded for completeness):
`fionn_extract`, `fionn_content_hash`, `fionn_plan_hash`, `fionn_filter_schema`,
`fionn_span`, `fionn_content_root`, `fionn_inclusion_proof`, `fionn_verify_proof`
(criol FIONN-BIND-01/03, WIRED & verified).

---

## Out-of-repo handoffs (fionn does not implement these)

### XREPO-01 — Downstream wiring of `value_span` / `locate` / `fionn-cas`

**Status:** RESOLVED downstream (2026-07-05) — criol reports FIONN-BIND-01(a+b)
and FIONN-BIND-03 **WIRED & verified** against the shipped primitives: real
byte-offset span (`span=[11,16]`), real Merkle compaction root
(`compaction_root=a2c9c1f6…`), verifiable inclusion with a runtime tamper check,
and epoch schema-filter + plan hash. No fabrication remains in criol's lineage
proof. fionn's part was already complete; retained here as the closed record.

fionn now provides everything the evidence/lineage substrate needs:

- `fionn_tape::value_span(json, path) -> Option<ByteSpan>` — literal `[start,end)`
  source byte range.
- `fionn_tape::locate(json, path) -> Option<Located>` — one-pass `{ span,
  decoded }` (raw span *and* decoded scalar; caller hashes whichever).
- `fionn_cas::{content_root, inclusion_proof, verify_proof, MerkleTree}` —
  canonical content-addressed root + proofs, generic over the hash
  (`Sha256Scheme` / `Blake3Scheme` / `content_root_par` behind features).

What remains is **downstream, in other repositories** (see criol's
`KNOWN_ISSUES.md` → `FIONN-BIND-01`):

1. **bowie** — expose intrinsics mirroring the existing `fionn_*` ones:
   a `fionn_span` / `fionn_locate` calling `fionn_tape`, and a `content_root`
   surfacing `fionn_cas`, wired through interp / JIT / AOT
   (`crates/fionn-bind`, `runtime/interpreter.rs`, `compiler/runtime.rs`,
   `compiler/llvm_codegen.rs`, `crates/bowie-net-capi`, `cli/build.rs`,
   `std/serialise/tape.bowie`).
2. **criol** — replace the placeholder offsets in `bind_evidence`
   (`0, content_hash.len()`) and the fabricated `compaction_root_for`
   (`content_hash + ":root"`) with real `fionn_span`/`content_root` calls, and
   tighten `valid_bound_span` to check `end <= tape_len`.
3. **Verification (criol's discipline)** — rebuild, re-run the repro, and a
   mutation check (a deliberately wrong offset / tampered leaf must make the
   assertion FAIL with a counterexample) before flipping `FIONN-BIND-01(a)/(b)`
   to RESOLVED.

All three steps are **done** (criol, 2026-07-05). Left as the record of what
shipped and how it was consumed.

### XREPO-02 — Content-hash basis is a downstream policy choice

`locate` returns **both** the raw span and the decoded scalar so the consumer
can choose its content-hash basis without a fionn change:

- **canonical** — hash `located.decoded` (e.g. `hi`, matching the existing
  `fionn_content_hash` semantics);
- **source-exact** — hash `located.span.slice(json)` (e.g. `"hi"` with quotes and
  escapes verbatim).

Which basis criol uses (and its number-normalization expectations) is a
downstream decision; fionn imposes neither. Note: `locate`'s decoded scalar is
the *verbatim* token for numbers (no re-normalization), which may differ from a
tape-parsed number's canonical form — consumers needing bit-identical numeric
canonicalization must normalize on their side.

### XREPO-03 — `content_root` shape is a stored-artifact compatibility contract

**Status:** OPEN (decision/awareness) — no code change required.

Once a consumer **stores** a `content_root` digest (e.g. a criol compaction
root), the tree *shape* is frozen: changing the fold rule changes every root and
invalidates stored roots/proofs. Established facts (fionn side):

- fionn's `content_root` is **bit-identical to the RFC 6962 (Certificate
  Transparency) Merkle Tree Hash** — verified for `n = 1..=64`, incl.
  non-powers-of-two (test `content_root_is_rfc6962_at_all_sizes`). It is therefore
  a standard, analyzed, interoperable root.
- This equivalence is pinned by that regression test; a future refactor cannot
  silently change the root without failing it.

**Downstream implication (not fionn's to perform):** consumers may rely on the
root being RFC 6962 (verify against CT tooling; add CT inclusion/consistency
proofs later without a root change). If a *different* shape is ever needed (e.g.
the append-only MMR for streaming compaction — a distinct root by construction),
it must be a separately-named primitive, never a silent swap. Full analysis:
[`docs/research/content-root-shapes.md`](./docs/research/content-root-shapes.md).

### XREPO-04 — Signature primitive for non-repudiation (criol FIONN-BIND-06)

> ✅ **Bowie side DONE 2026-07-06.** `fionn-sig` (Ed25519) is now exposed as three
> Bowie intrinsics at full interp/JIT/AOT parity (verified identical): `fionn_sign`
> (message + 32-byte `secret_key_hex` → 64-byte signature hex), `fionn_verify_sig`
> (message + `signature_hex` + `public_key_hex` → `"true"`/`"false"`),
> `fionn_public_key` (`secret_key_hex` → 32-byte public key hex). Keys are
> caller-owned (no key management). Marshalling in `crates/fionn-bind`
> (`fionn_sign`/`fionn_verify_sig`/`fionn_public_key`, non-vacuous unit test: valid
> ⇒ true, tampered message / wrong key ⇒ false, malformed ⇒ Err); C-ABI
> `bowie_fionn_sign`/`_verify_sig`/`_public_key` in `bowie-net-capi`; interp/JIT/
> `build.rs` arms + `llvm_codegen` routing; stdlib wrappers in
> `std/serialise/tape.bowie`. **Criol now owes** the `signature`/`signed_by` field
> on `LineageProof` (sign the compaction root at emit, verify at firewall/hub).

**Status:** fionn side **DONE** (crate `fionn-sig`, 2026-07-05); downstream wiring
OPEN in bowie + criol.

criol's lineage is tamper-evident (hashes/roots) but not non-repudiable — a hash
proves *what*, never *who*. criol requested a mechanism-only signature primitive.
Shipped in fionn as the **`fionn-sig`** crate (re-exported `fionn::sig`):

- `SignatureScheme` trait — `sign(message, secret_key)` / `verify(message,
  signature, public_key)` over opaque bytes; generic over the algorithm.
- `Ed25519Scheme` behind the `ed25519` feature (umbrella: `sig-ed25519`); no
  crypto dependency by default. Keys are caller-owned (fionn does no key
  management). Non-vacuously tested: valid ⇒ true; wrong key / tampered message /
  tampered signature ⇒ false; malformed key/sig ⇒ `Err`.

**Downstream (not fionn's to perform):** bowie exposes `sign`/`verify_sig`
intrinsics (hex in/out) at interp/JIT/AOT parity; criol adds a `signature` /
`signed_by` field to `LineageProof`, signs the compaction root at emit, verifies
at the firewall/hub. Until wired, criol stays tamper-evident only (no
non-repudiation claim).

### XREPO-05 — Newer fionn primitives not yet exposed as Bowie intrinsics

> ✅ **Bowie side DONE 2026-07-06 for the actionable primitives (interp/JIT/AOT
> parity verified):**
> - `fionn_locate` — already wired (this predates the note; `std.serialise.tape`).
> - **`fionn_locate_trie`** — multi-path single-walk; returns a JSON array
>   positionally matching the input paths, each `fionn_locate`-shaped or `null`.
> - **`fionn_content_root_blake3`** — BLAKE3 content root (distinct shape from the
>   sha256 `fionn_content_root`; never interchanged for a stored artifact).
> - **`content_root_par`** — adopted *transparently*: `fionn_content_root` now
>   calls `content_root_par` internally (byte-identical RFC-6962 root, never
>   slower), so criol gets the parallel build with no API change.
>
> **Deliberately deferred (fionn's own guidance):** `fionn_cas::Mmr` is behind
> fionn's **`experimental`** feature ("NOT stable API; exists to measure value
> before any integration decision") and has **no current consumer** — exposing a
> stateful streaming-root handle speculatively is not warranted; picked up when
> criol adopts streaming compaction. `Blake3Scheme` as an *alternate content-hash
> for `fionn_content_root`* is not swapped in (XREPO-03: sha256 is the frozen
> stored-root basis); it is available as the separate `fionn_content_root_blake3`.

**Status:** fionn side **DONE** (shipped + tested); Bowie intrinsics **not yet
created**. These landed after the FIONN-BIND-01 wiring, so no downstream binding
exists for them. None is *blocking* criol today (its current flow uses the
already-exposed `fionn_span`/`fionn_content_root`), but each unlocks a measured
improvement once bowie surfaces it. Fix-sites and shapes are in the **BOWIE
pick-up list** at the top of this file.

- **`fionn_tape::locate`** — one-pass `{span, decoded}`. A `fionn_locate`
  intrinsic lets criol drop the separate `fionn_span` + extract calls (~3× on the
  per-span bind path; see `docs/performance/span-and-cas.md`).
- **`fionn_cas::Mmr`** — append-only Merkle Mountain Range. Needed if/when criol
  wants streaming compaction (append root in O(log n) vs O(n) rebuild). Its root
  is a **distinct shape** from `content_root` (see XREPO-03) — expose as a
  separate intrinsic/handle, never a silent replacement.
- **`fionn_tape::locate_trie`** — multi-path single-walk extraction (5–14×).
- **`fionn_cas::content_root_par` / `Blake3Scheme`** — parallel build and an
  alternate hash, both feature-gated; scale options only.

No fionn code is owed; these are flagged so bowie can pick them up when the
consumer need arises.

### Other criol FIONN-BIND items — not fionn's code

Recorded for tracking; none are fionn-repo work:

- **FIONN-BIND-02 (graph-CRDT)** — OPEN, **bowie** task. The graph ops
  (`graph_sorted_merge`/`compute_delta`/`apply_delta`) are registered only in
  bowie's AOT C-ABI, not the interp/JIT arm; criol's parity verification failed.
  Fix site is bowie `crates/fionn-bind` + interp/JIT dispatch. The `fionnx` graph
  crates live in **bowie/crates, not fionn** (confirmed: no `fionnx`/graph-CRDT
  code in this repo).
- **FIONN-BIND-04 (replay)** — OPEN, **criol** task; an in-language implementation
  on top of the shipped tape/plan primitives (unblocked).
- **FIONN-BIND-05 (version pinning)** — OPEN, mostly **criol** build config
  (pin/vendor/lockfile). fionn's only part is publishing a stable version; not
  done here (release requires explicit authorization).

## In-repo defects

### FIONN-DIFF-01 — `diff_tapes` patch values dropped keys after an empty container — FIXED 2026-10-18

`serialize_value` (fionn-diff `diff_tape.rs`) always stepped one node past a container to skip its
end marker. The tape has no end node for an empty `{}` / `[]`, so the step swallowed the next key:
`{"a":{},"b":{},"c":null}` came out as `{"a":{},{},null}` in `add`/`replace` values. The same
function's string escaper also passed control characters other than `\n \r \t` through raw.
Both produced invalid JSON Patch text. Found by fleet (fleetd's live WebSocket patches for new
sessions failed `JSON.parse` in the browser). Fixed: `skip_end` only steps past a real end node;
every char below U+0020 is escaped as `\u00XX`. Regression test:
`fleet/crates/fleetd/src/fj.rs` `patch_values_keep_keys_after_empty_objects_and_escape_control_chars`.

### FIONN-REPO-01 — ledger, object-store, cas and sig crates uncommitted (koala KOALA-004) — FIXED 2026-11-07

`fionn-ledger`, `fionn-object-store`, `fionn-cas` and `fionn-sig` existed only in the working
tree while solo and koala depended on them by path, so there was no committed state to build
or restore from. Committed in `9e3c7b5` on branch `koala/ledger-hardening` (not yet merged
to `main`).

### FIONN-LEDGER-01 — `DirectoryLedger` held its lock fd for life; threads sharing it were not excluded (koala KOALA-055) — FIXED 2026-11-07

`DirectoryLedger::open` opened `<root>/lock` once and kept it, and `with_lock` `flock`ed that
one descriptor. A process opening many ledgers held one fd per ledger (koala: ~960 after 2.75
days). And `flock` belongs to the open file description, so every thread sharing one ledger
held the lock at once: two appends at the same head both reached `publish`, and the loser got
`Io(AlreadyExists)` from the record hard link instead of `CursorConflict`. Fixed: an
in-process mutex per ledger excludes threads; the lock file is opened, locked and closed
inside each operation, so no descriptor is held between operations; `publish` maps a hard
link's `AlreadyExists` to `CursorConflict` / `FenceConflict` and removes its staged copy.
Regression tests: `threads_sharing_one_ledger_are_mutually_excluded`,
`shared_ledger_losers_see_cursor_conflict`, `publish_collision_maps_to_cursor_conflict`
(`fionn-ledger/src/lib.rs`), `open_ledgers_hold_no_descriptors`
(`fionn-ledger/tests/descriptors.rs`).

### FIONN-LEDGER-02 — ledger and object-store costs that grew with use (koala KOALA-062) — FIXED 2026-12-06

(1) `DirectoryLedger::open` read and hashed every record on every open. Now a `verified`
stamp beside the records remembers how far the content sweep got; an open checks only
records appended since, and starts no thread when there are none. Every read still
re-checks its record's content root; `DirectoryLedger::verify_all()` re-checks every body on
demand. (2) `read_record` read each file whole and `replay` returns the whole ledger. Records
are now read header-first into an exactly-sized buffer (a corrupt length cannot drive an
allocation), and `LedgerStore::replay_from(after, visit)` streams records `REPLAY_WINDOW`
(256) at a time (`ObjectLedger` walks its chain once). (3) `ObjectStoreAdapter::new` built a
tokio runtime per adapter; adapters now share one process-wide runtime (`with_runtime`
still takes a caller's). Commits `a628785` and the one adding this entry. Tests:
`open_verifies_only_records_appended_since_the_stamp`, `stamp_beyond_head_is_ignored`,
`replay_from_streams_in_windows`, `oversized_length_field_is_corrupt_not_an_allocation`,
`adapters_share_one_runtime`.

### FIONN-LEDGER-03 — every append paid three full fsyncs (proofs-machine) — FIXED 2026-12-06

An append synced the staged record, the `records/` directory and the `staging/` directory.
On macOS each is `F_FULLFSYNC`: ~12 ms an append, most of `proofs check`'s per-run floor.
Fixed: the `staging/` sync is gone for everyone (staging is never read as state, so residue
after a crash is harmless): ~8 ms. New `Durability::Batched { every }` via
`DirectoryLedger::open_with(root, durability)` keeps each record's own fsync but syncs
`records/` only every `every` appends, on `DirectoryLedger::sync()`, before any fence claim,
and on drop: ~4 ms an append, plus one ~3.5 ms sync at the end. `Durability::Full` (what
`open` uses) is unchanged. Under `Batched` a crash (not a process exit) can lose appends
since the last sync; see the `Durability` docs. Tests:
`batched_durability_syncs_every_n_on_sync_and_before_claims`,
`appends_leave_no_staging_residue`.

### FIONN-LEDGER-05 — no read-only way to follow another device's ledger (solo-keep multi-writer merge) — FIXED 2026-12-06 (not yet in `../fionn`)

Asked by: solo-linkup (for the owner, 2026-12-06: "tell fionn to tell solo-keep to make this
change. and await its conclusion").

The owner's design: several devices write one solo-keep library, each to its own fenced
`DirectoryLedger` (`home/log/<device>`), and fionn's causal model merges them. Today
solo-keep replays only its own device's ledger, so a second device's writes are never seen
and linkup must run a single writer. Wanted, in solo-keep (handed to solo-keep; fionn does
not write ../solo-keep): replay every `home/log/*` ledger read-only into one `CausalDag`,
write only to its own ledger, fold deterministically whatever the read order, LWW with a
total tie-break, an `Engine::refresh()` that reads other ledgers from their last offsets,
and tests (same/different items either order, never appends to another's ledger,
obliterate holds across devices).

fionn's part: name the API (fionn-causal `CausalDag` + `topological_sort`, whose
`confluent_cmp` order — hlc, fork-choice hash, `EffectId` — is independent of insertion
order; `Frontier`/`TipSet` for per-item tips) and fix the gap: `DirectoryLedger::open`
creates directories and takes a write `flock`, so it cannot read a ledger on a read-only
mount and contends with that ledger's writer.


Fixed: `fionn_ledger::LedgerReader` (32f7666) follows a ledger without writing or locking.
Tests: `follows_a_writer_without_writing`, `reads_a_read_only_directory`, `detects_a_rewrite`,
`missing_ledger_is_an_error`. While a writer swaps its directory, `record` and `read_after` see
"no record"; only `head`/`open` report the missing directory.

solo-keep's part (its KEEP-1) is built and tested in `solo-keep@ASK-4e61bc11`: `Host::open`
merges every ledger under `home/log`, `Host::refresh` takes in later writes. It orders
concurrent effects by (hlc, `EffectId`) itself, not with `topological_sort`, whose tie-break
uses std's `DefaultHasher` and so may differ between builds.

To land, in order: this branch into `../fionn`'s checkout; solo-keep's `fionn-ledger` path back
to `../fionn/crates/fionn-ledger` and its change into `../solo-keep`; then linkup.

### FIONN-LEDGER-04 — every cold open re-read every fence marker (proofs-machine) — FIXED 2026-12-06

`current_fence_locked`, on a cold cache (every `open`), read every file in `fences/` to check
its content against its name; a ledger gains a marker per writer session, so opens grew
without bound. Fixed as FIONN-LEDGER-02 did for records: a `fences.verified` stamp records how
many markers have passed, and only newer ones are read. Test:
`open_checks_only_fence_markers_since_the_stamp`. proofs-machine's other observation (a
one-shot writer claims a fence every run) needs no API change: `current_fence()`, `head()`,
`compare_and_append(head, fence, …)` appends without claiming; the cursor CAS excludes
interleaved writers, and a claim is only needed to fence out an older live writer.
