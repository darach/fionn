// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Executable evidence runner for Fionn conditional object stores.

use fionn_ledger::conformance::verify_conditional_store;
use fionn_object_store::ObjectStoreAdapter;
use serde_json::json;
use std::env;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = env::args().skip(1);
    let url = arguments
        .next()
        .ok_or("usage: fionn-object-store-conformance <url> <fresh-prefix>")?;
    let prefix = arguments
        .next()
        .ok_or("usage: fionn-object-store-conformance <url> <fresh-prefix>")?;
    if arguments.next().is_some() {
        return Err("usage: fionn-object-store-conformance <url> <fresh-prefix>".into());
    }

    let adapter = ObjectStoreAdapter::from_url_opts(&url, env::vars())?;
    let report = verify_conditional_store(&adapter, &prefix)?;
    println!(
        "{}",
        json!({
            "contract": "fionn.conditional-object-store/v1",
            "checks": report.checks(),
            "result": "conformant"
        })
    );
    Ok(())
}
