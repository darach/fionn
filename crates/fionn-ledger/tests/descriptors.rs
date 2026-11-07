// SPDX-License-Identifier: MIT OR Apache-2.0
//! KOALA-055: an open `DirectoryLedger` holds no file descriptor between operations.
//!
//! Its own test binary, with a single test, so no concurrently running test opens or
//! closes descriptors while they are being counted.
#![cfg(unix)]

use fionn_ledger::{Cursor, DirectoryLedger, Fence, LedgerStore, Verification};
use std::time::Duration;

fn open_descriptors() -> usize {
    // `/dev/fd` exists on Linux and macOS; reading it costs one fd, the same each call.
    std::fs::read_dir("/dev/fd").unwrap().count()
}

#[test]
fn open_ledgers_hold_no_descriptors() {
    let base = std::env::temp_dir().join(format!("fionn-ledger-fds-{}", std::process::id()));
    let before = open_descriptors();
    let ledgers: Vec<DirectoryLedger> = (0..64)
        .map(|i| {
            let ledger = DirectoryLedger::open(base.join(i.to_string())).unwrap();
            let fence = ledger.claim_fence(Fence(0)).unwrap();
            ledger.compare_and_append(Cursor(0), fence, b"x").unwrap();
            ledger
        })
        .collect();
    // Let every background verification sweep finish, so its reads are closed too.
    for ledger in &ledgers {
        for _ in 0..400 {
            if ledger.verification() != Verification::Pending {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let after = open_descriptors();
    assert!(
        after <= before,
        "64 open ledgers hold {} descriptors (before {before}, after {after})",
        after.saturating_sub(before)
    );
    drop(ledgers);
    std::fs::remove_dir_all(base).ok();
}
