# fionn-ledger

A small Fionn mechanism for durable, fenced compare-and-append over opaque
bytes. Service policy, payload interpretation, lifecycle, and provider choice
remain with the caller.

`DirectoryLedger` supplies the local filesystem refinement. `ObjectLedger`
supplies the provider-neutral refinement over linearizable read, immutable
create-if-absent, and versioned compare-and-swap. It stores one mutable head and
immutable content-addressed records; only the chain reachable from the head is
replay authority.

Lost append responses are recovered only by finding the exact append in that
reachable chain. Lost fence-claim responses are indeterminate and never grant
ownership, because a numeric generation cannot identify the winning claimant.
`MemoryObjectStore` is the deterministic fake and can fail a head CAS before or
after its linearization point.
