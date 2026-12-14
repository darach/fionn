// SPDX-License-Identifier: MIT OR Apache-2.0
//! # fionn
//!
//! A Swiss Army knife for JSON with SIMD acceleration.
//!
//! This crate re-exports all fionn sub-crates for convenience.

#![deny(missing_docs)]
#![deny(rust_2018_idioms)]
#![deny(clippy::pedantic)]
#![allow(clippy::assert_is_empty)]
#![deny(clippy::nursery)]

// Core types
pub use fionn_core as core;
pub use fionn_core::error;
pub use fionn_core::path;
pub use fionn_core::schema;
pub use fionn_core::{DsonError, DsonOperation, MergeStrategy, OperationValue, Result};

// Tape
pub use fionn_tape as tape;

// Durable compare-and-append ledger
pub use fionn_ledger as ledger;

// Content-addressed accumulation (Merkle root + inclusion proofs)
pub use fionn_cas as cas;

// Detached digital signatures (non-repudiation), generic over the algorithm
pub use fionn_sig as sig;

// Operations and processors
pub use fionn_ops as ops;
pub use fionn_ops::operations;
pub use fionn_ops::processor;
pub use fionn_ops::{BlackBoxProcessor, CanonicalOperationProcessor, SimdDsonProcessor};

// Streaming
pub use fionn_stream as stream;
pub use fionn_stream::jsonl_dson;
pub use fionn_stream::skiptape;
pub use fionn_stream::streaming;

// CRDT
pub use fionn_crdt as crdt;

// Transactions
pub use fionn_tx as tx;

// Gron
pub use fionn_gron as gron;

// Diff
pub use fionn_diff as diff;

// Pool
pub use fionn_pool as pool;

// SIMD utilities
pub use fionn_simd as simd;
