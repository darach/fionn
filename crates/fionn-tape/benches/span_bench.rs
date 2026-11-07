// SPDX-License-Identifier: MIT OR Apache-2.0
// Benchmarks: missing_docs - criterion_group! macro generates undocumentable code
#![allow(missing_docs)]
// Benchmarks: clippy lints relaxed for benchmark code (not production)
#![allow(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(unexpected_cfgs)]
//! Benchmarks for `fionn_tape::value_span` (byte-offset span lookup).
//!
//! Comparisons:
//!  * `value_span` (parse-free source scan) vs. the existing tape path
//!    (`DsonTape::parse` + `resolve_path` + `extract_value_simd`) for a
//!    one-shot lookup starting from a `&str` — apples-to-apples.
//!  * Repeated lookups on the same document, to show the amortization crossover
//!    where building the tape once wins over rescanning per lookup.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

use fionn_tape::{CompiledLocator, DsonTape, locate, value_span};

/// Build an object with `n` fields, each `"fI": {"a":I,"b":"valI","c":[..]}`.
fn make_doc(n: usize) -> String {
    let mut s = String::from("{");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "\"f{i}\":{{\"a\":{i},\"b\":\"val{i}\",\"c\":[{},{},{}]}}",
            i * 2,
            i * 3,
            i * 5
        ));
    }
    s.push('}');
    s
}

fn one_shot(c: &mut Criterion) {
    let mut group = c.benchmark_group("locate_one_shot");
    for &n in &[10usize, 100, 1000] {
        let doc = make_doc(n);
        // Early (first field) and late (last field) targets: the late one forces
        // both approaches to traverse the whole document.
        let early = "f0.a".to_string();
        let late = format!("f{}.a", n - 1);
        group.throughput(Throughput::Bytes(doc.len() as u64));

        for (label, path) in [("early", &early), ("late", &late)] {
            group.bench_with_input(
                BenchmarkId::new(format!("value_span/{label}"), n),
                &doc,
                |b, doc| b.iter(|| black_box(value_span(black_box(doc), black_box(path)).unwrap())),
            );
            group.bench_with_input(
                BenchmarkId::new(format!("tape_parse_resolve/{label}"), n),
                &doc,
                |b, doc| {
                    b.iter(|| {
                        let tape = DsonTape::parse(black_box(doc)).unwrap();
                        let idx = tape.resolve_path(black_box(path)).unwrap().unwrap();
                        black_box(tape.extract_value_simd(idx))
                    })
                },
            );
        }
    }
    group.finish();
}

fn repeated_lookups(c: &mut Criterion) {
    let mut group = c.benchmark_group("locate_repeated_16");
    let n = 1000usize;
    let doc = make_doc(n);
    // 16 distinct late-ish paths on the same document.
    let paths: Vec<String> = (0..16).map(|k| format!("f{}.a", n - 1 - k)).collect();
    group.throughput(Throughput::Elements(paths.len() as u64));

    group.bench_function("value_span_rescans", |b| {
        b.iter(|| {
            for p in &paths {
                black_box(value_span(black_box(&doc), p).unwrap());
            }
        })
    });
    group.bench_function("tape_parse_once_then_resolve", |b| {
        b.iter(|| {
            let tape = DsonTape::parse(black_box(&doc)).unwrap();
            for p in &paths {
                let idx = tape.resolve_path(p).unwrap().unwrap();
                black_box(tape.extract_value_simd(idx));
            }
        })
    });
    group.finish();
}

// ---- Cross-library one-shot locate baselines ------------------------------
// Each locates the value at an object path starting from a `&str`, the same job
// `value_span` does. serde_json / simd_json fully materialize a DOM; sonic-rs
// does a lazy pointer get; `value_span` does a raw byte scan.

fn serde_locate(json: &str, keys: &[&str]) {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    let mut cur = Some(&v);
    for k in keys {
        cur = cur.and_then(|c| c.get(*k));
    }
    black_box(cur);
}

fn simd_locate(json: &str, keys: &[&str]) {
    use simd_json::prelude::*;
    let mut bytes = json.as_bytes().to_vec();
    let v = simd_json::to_borrowed_value(&mut bytes).unwrap();
    let mut cur = Some(&v);
    for k in keys {
        cur = cur.and_then(|c| c.get(*k));
    }
    black_box(cur);
}

fn sonic_locate(json: &str, keys: &[&str]) {
    let got = sonic_rs::get_from_str(json, keys.iter().copied());
    black_box(got.ok());
}

/// Object of `n` fields, each a large string value of `filler` bytes. Exercises
/// the string-scanning path (skipping big string values to reach a late field).
fn make_big_string_doc(n: usize, filler: usize) -> String {
    let big = "x".repeat(filler);
    let mut s = String::from("{");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("\"f{i}\":\"{big}\""));
    }
    s.push('}');
    s
}

fn big_string_values(c: &mut Criterion) {
    let mut group = c.benchmark_group("locate_big_strings");
    for &(n, filler) in &[(200usize, 256usize), (50, 4096)] {
        let doc = make_big_string_doc(n, filler);
        let early = "f0".to_string();
        let late = format!("f{}", n - 1);
        group.throughput(Throughput::Bytes(doc.len() as u64));
        for (label, path) in [("early", &early), ("late", &late)] {
            group.bench_with_input(
                BenchmarkId::new(format!("value_span/{label}"), format!("{n}x{filler}")),
                &doc,
                |b, doc| b.iter(|| black_box(value_span(black_box(doc), black_box(path)).unwrap())),
            );
        }
    }
    group.finish();
}

fn locate_vs_libs(c: &mut Criterion) {
    let mut group = c.benchmark_group("locate_vs_libs");
    for &n in &[100usize, 1000] {
        let doc = make_doc(n);
        let last = format!("f{}", n - 1);
        let targets: [(&str, &str, [&str; 2]); 2] = [
            ("early", "f0.a", ["f0", "a"]),
            ("late", "", [last.as_str(), "a"]),
        ];
        group.throughput(Throughput::Bytes(doc.len() as u64));

        for (label, dotted, keys) in &targets {
            let dotted_path = if dotted.is_empty() {
                format!("f{}.a", n - 1)
            } else {
                (*dotted).to_string()
            };
            group.bench_with_input(
                BenchmarkId::new(format!("fionn_value_span/{label}"), n),
                &doc,
                |b, doc| b.iter(|| black_box(value_span(black_box(doc), &dotted_path).unwrap())),
            );
            group.bench_with_input(
                BenchmarkId::new(format!("sonic_rs_get/{label}"), n),
                &doc,
                |b, doc| b.iter(|| sonic_locate(black_box(doc), keys)),
            );
            group.bench_with_input(
                BenchmarkId::new(format!("simd_json_dom/{label}"), n),
                &doc,
                |b, doc| b.iter(|| simd_locate(black_box(doc), keys)),
            );
            group.bench_with_input(
                BenchmarkId::new(format!("serde_json_dom/{label}"), n),
                &doc,
                |b, doc| b.iter(|| serde_locate(black_box(doc), keys)),
            );
        }
    }
    group.finish();
}

/// Single-pass `locate` (span + decoded value) vs. the multi-pass pattern a
/// consumer uses today to obtain both: a `value_span` scan plus a tape
/// parse/resolve/extract. (A real consumer also re-parses again for the content
/// hash, so the true redundancy is even higher.)
fn single_pass_locate(c: &mut Criterion) {
    let mut group = c.benchmark_group("single_pass_locate");
    for &n in &[100usize, 1000] {
        let doc = make_doc(n);
        let path = format!("f{}.b", n - 1); // a late string field
        group.throughput(Throughput::Bytes(doc.len() as u64));

        group.bench_with_input(
            BenchmarkId::new("span_plus_tape_extract", n),
            &doc,
            |b, doc| {
                b.iter(|| {
                    let span = value_span(black_box(doc), &path).unwrap();
                    let tape = DsonTape::parse(black_box(doc)).unwrap();
                    let idx = tape.resolve_path(&path).unwrap().unwrap();
                    let val = tape.extract_value_simd(idx);
                    black_box((span, val))
                })
            },
        );

        group.bench_with_input(BenchmarkId::new("locate", n), &doc, |b, doc| {
            b.iter(|| black_box(locate(black_box(doc), &path).unwrap()));
        });
    }
    group.finish();
}

/// `locate_trie` (arbitrary-depth, shared-prefix single walk) vs. one `locate`
/// per nested path.
fn batch_locate(c: &mut Criterion) {
    use fionn_tape::locate_trie;
    let mut group = c.benchmark_group("batch_locate");
    let n = 1000usize;
    let doc = make_doc(n);
    for &k in &[8usize, 64] {
        // k record prefixes, two sub-fields each (`.a`, `.b`) → 2k nested paths.
        let names: Vec<String> = (0..k)
            .flat_map(|j| {
                let f = (j * n) / k;
                [format!("f{f}.a"), format!("f{f}.b")]
            })
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let compiled = CompiledLocator::new(&refs);
        let count = refs.len();
        group.throughput(Throughput::Elements(count as u64));

        group.bench_with_input(
            BenchmarkId::new("individual_locate", count),
            &doc,
            |b, doc| {
                b.iter(|| {
                    for nm in &refs {
                        black_box(locate(black_box(doc), nm).unwrap());
                    }
                });
            },
        );
        group.bench_with_input(BenchmarkId::new("locate_trie", count), &doc, |b, doc| {
            b.iter(|| black_box(locate_trie(black_box(doc), &refs).unwrap()));
        });
        group.bench_with_input(
            BenchmarkId::new("compiled_locator", count),
            &doc,
            |b, doc| b.iter(|| black_box(compiled.locate(black_box(doc)).unwrap())),
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    one_shot,
    repeated_lookups,
    big_string_values,
    single_pass_locate,
    batch_locate,
    locate_vs_libs
);
criterion_main!(benches);
