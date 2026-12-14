// SPDX-License-Identifier: MIT OR Apache-2.0
//! Byte-offset spans over source JSON.
//!
//! [`DsonTape::resolve_path`](crate::DsonTape::resolve_path) locates a value by
//! its *tape node index*. The underlying SIMD-JSON tape does not retain source
//! byte positions, and [`DsonTape::parse`](crate::DsonTape::parse) mutates its
//! buffer in place while decoding escapes — so neither the tape nor its stored
//! bytes can recover the *original* source offsets of a value.
//!
//! [`value_span`] fills that gap: it locates the literal `[start, end)` byte
//! range of the value at a path within the **original** source JSON. It scans
//! the source directly and never builds or mutates a tape, so it has no effect
//! on tape parse/resolve/extract throughput.
//!
//! Path semantics (dotted fields, `[n]` array indices) match
//! [`DsonTape::resolve_path`](crate::DsonTape::resolve_path): both parse the
//! path via [`fionn_core::parse_simd_ref_into`].

use std::borrow::Cow;

use fionn_core::{DsonError, PathComponentRef, Result, parse_simd_ref_into};
use memchr::memchr2;

/// A byte range `[start, end)` locating a value within source JSON.
///
/// `json[start..end]` is exactly the value's source text — including the
/// delimiters for strings (`"…"`), objects (`{…}`), and arrays (`[…]`), with
/// surrounding whitespace excluded. For any located value the range satisfies
/// `start < end <= json.len()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    /// Byte offset of the first byte of the value.
    pub start: usize,
    /// Byte offset one past the last byte of the value.
    pub end: usize,
}

impl ByteSpan {
    /// Length of the span in bytes.
    #[must_use]
    #[inline]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Whether the span is empty. Always `false` for a value returned by
    /// [`value_span`]; provided to satisfy the `len`/`is_empty` clippy pairing.
    #[must_use]
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// The source substring this span refers to.
    ///
    /// # Panics
    /// Panics if `start`/`end` are not char boundaries of `json`. Spans returned
    /// by [`value_span`] for that same `json` are always valid boundaries.
    #[must_use]
    #[inline]
    pub fn slice<'a>(&self, json: &'a str) -> &'a str {
        &json[self.start..self.end]
    }
}

/// Locate the byte span of the value at `path` within `json`.
///
/// Returns `Ok(Some(span))` where `json[span.start..span.end]` is the value's
/// source text, `Ok(None)` if the path does not resolve, and an error only if
/// `json` is structurally malformed along the resolved path. An empty `path`
/// selects the whole document (its root value).
///
/// The returned span always satisfies `span.start < span.end <= json.len()`,
/// mirroring the `0 <= start < end <= len` invariant that consumers rely on.
///
/// ```
/// use fionn_tape::value_span;
/// let json = r#"{"user": {"id": 42}, "tag": "hi"}"#;
/// let s = value_span(json, "user.id").unwrap().unwrap();
/// assert_eq!(s.slice(json), "42");
/// let t = value_span(json, "tag").unwrap().unwrap();
/// assert_eq!(t.slice(json), r#""hi""#); // quotes included
/// assert!(value_span(json, "missing").unwrap().is_none());
/// ```
///
/// # Errors
/// Returns [`DsonError::ParseError`] if an object, array, or string encountered
/// while walking the path is unterminated or otherwise malformed.
pub fn value_span(json: &str, path: &str) -> Result<Option<ByteSpan>> {
    let b = json.as_bytes();
    let Some(start) = resolve_value_start(b, path)? else {
        return Ok(None);
    };
    let end = scan_value(b, start)?;
    Ok(Some(ByteSpan { start, end }))
}

/// Enumerate the members of the top-level JSON object in one pass.
///
/// Returns each literal name and its value's byte span in document order.
/// A non-object or empty object yields an empty list. This uses the same scanner
/// as [`locate`], so the spans match those returned by a lookup.
///
/// ```
/// use fionn_tape::members;
/// let json = r#"{"a.b/c": {"k": 1}, "n": 7, "s": "a\"b"}"#;
/// let m = members(json).unwrap();
/// assert_eq!(m[0].0, "a.b/c");                 // literal name, dots and slash intact
/// assert_eq!(m[0].1.slice(json), r#"{"k": 1}"#); // verbatim object value
/// assert_eq!(m[2].1.slice(json), r#""a\"b""#);   // escape preserved
/// ```
///
/// # Errors
/// Returns [`DsonError::ParseError`] on malformed object source.
pub fn members(json: &str) -> Result<Vec<(String, ByteSpan)>> {
    let b = json.as_bytes();
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return Ok(Vec::new()); // not an object → no members
    }
    let mut out = Vec::new();
    i = skip_ws(b, i + 1);
    if b.get(i) == Some(&b'}') {
        return Ok(out); // empty object
    }
    loop {
        i = skip_ws(b, i);
        if b.get(i) != Some(&b'"') {
            return Err(DsonError::ParseError("expected object key".to_string()));
        }
        let (key, after_key) = read_key(b, i)?;
        i = skip_ws(b, after_key);
        if b.get(i) != Some(&b':') {
            return Err(DsonError::ParseError(
                "missing ':' after object key".to_string(),
            ));
        }
        i = skip_ws(b, i + 1);
        let vs = i;
        let ve = scan_value(b, vs)?;
        out.push((key.into_owned(), ByteSpan { start: vs, end: ve }));
        i = skip_ws(b, ve);
        match b.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => break,
            _ => {
                return Err(DsonError::ParseError(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
    Ok(out)
}

/// A located value: its byte span plus its decoded scalar form.
///
/// Produced by [`locate`]. The raw source text is `span.slice(json)`; the decoded
/// scalar is `decoded`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located<'a> {
    /// Byte range of the value in the source (raw text via [`ByteSpan::slice`]).
    pub span: ByteSpan,
    /// Decoded scalar value of the located node:
    /// - a JSON string → its unescaped contents (no surrounding quotes);
    /// - a number / `true` / `false` / `null` → the verbatim token;
    /// - an object or array → `None` (use [`span`](Located::span) for the bytes).
    pub decoded: Option<Cow<'a, str>>,
}

/// Locate the value at `path` in a single pass, returning both its byte span and
/// its decoded scalar value.
///
/// This is the one-pass form of [`value_span`] plus value extraction: from a
/// single scan you get the raw source text (`located.span.slice(json)`) *and* the
/// canonical scalar (`located.decoded`). It avoids the redundant re-traversal a
/// consumer would otherwise pay to obtain both.
///
/// Hashing is intentionally left to the caller (this crate has no cryptographic
/// dependency): hash `span.slice(json)` for a source-exact digest, or `decoded`
/// for a canonical-value digest.
///
/// ```
/// use fionn_tape::locate;
/// let json = r#"{"s": "a\"b", "n": 42, "o": {"k": 1}}"#;
/// let s = locate(json, "s").unwrap().unwrap();
/// assert_eq!(s.span.slice(json), r#""a\"b""#);   // raw: quotes + escapes
/// assert_eq!(s.decoded.as_deref(), Some("a\"b")); // decoded contents
/// let n = locate(json, "n").unwrap().unwrap();
/// assert_eq!(n.decoded.as_deref(), Some("42"));
/// let o = locate(json, "o").unwrap().unwrap();
/// assert_eq!(o.decoded, None);                    // container: use the span
/// assert_eq!(o.span.slice(json), r#"{"k": 1}"#);
/// ```
///
/// # Errors
/// Returns [`DsonError::ParseError`] on malformed source along the path.
pub fn locate<'a>(json: &'a str, path: &str) -> Result<Option<Located<'a>>> {
    let b = json.as_bytes();
    let Some(start) = resolve_value_start(b, path)? else {
        return Ok(None);
    };
    let end = scan_value(b, start)?;
    let decoded = decode_located(b, start, end)?;
    Ok(Some(Located {
        span: ByteSpan { start, end },
        decoded,
    }))
}

/// Navigate `path` and return the start byte index of the located value (first
/// non-whitespace byte), or `None` if the path does not resolve.
fn resolve_value_start(b: &[u8], path: &str) -> Result<Option<usize>> {
    let mut components = Vec::new();
    parse_simd_ref_into(path, &mut components);

    let mut pos = skip_ws(b, 0);
    for component in &components {
        pos = match component {
            PathComponentRef::Field(name) => match enter_field(b, pos, name)? {
                Some(next) => next,
                None => return Ok(None),
            },
            PathComponentRef::ArrayIndex(index) => match enter_index(b, pos, *index)? {
                Some(next) => next,
                None => return Ok(None),
            },
        };
    }

    let start = skip_ws(b, pos);
    if start >= b.len() {
        return Ok(None);
    }
    Ok(Some(start))
}

/// Decode the scalar at `[start, end)` for [`locate`]. `b[start]` is the first
/// byte of a complete value (as produced by navigation + [`scan_value`]).
fn decode_located(b: &[u8], start: usize, end: usize) -> Result<Option<Cow<'_, str>>> {
    match b[start] {
        b'"' => {
            let inner = &b[start + 1..end - 1];
            if inner.contains(&b'\\') {
                Ok(Some(Cow::Owned(decode_string(inner)?)))
            } else {
                let s = std::str::from_utf8(inner).map_err(|_| {
                    DsonError::ParseError("invalid UTF-8 in JSON string".to_string())
                })?;
                Ok(Some(Cow::Borrowed(s)))
            }
        }
        // Objects / arrays are not scalars; the caller uses the raw span.
        b'{' | b'[' => Ok(None),
        // number / true / false / null: verbatim token.
        _ => {
            let s = std::str::from_utf8(&b[start..end])
                .map_err(|_| DsonError::ParseError("invalid UTF-8 in JSON token".to_string()))?;
            Ok(Some(Cow::Borrowed(s)))
        }
    }
}

/// A node in the path trie used by [`CompiledLocator`]. Children are small, so
/// a linear scan beats a map. Node ids index an arena `Vec<TrieNode>`.
#[derive(Clone, Debug)]
struct TrieNode<'p> {
    fields: Vec<(Cow<'p, str>, usize)>,
    indices: Vec<(usize, usize)>,
    terminals: Vec<usize>,
}

impl TrieNode<'_> {
    const fn empty() -> Self {
        Self {
            fields: Vec::new(),
            indices: Vec::new(),
            terminals: Vec::new(),
        }
    }
}

/// A reusable multi-path JSON locator.
///
/// Path parsing and trie construction happen once in [`CompiledLocator::new`].
/// Each call to [`CompiledLocator::locate`] then performs only the shared source
/// traversal and scalar decoding. This is the steady-state form of
/// [`locate_trie`] for schemas reused across many records.
#[derive(Clone, Debug)]
pub struct CompiledLocator {
    arena: Vec<TrieNode<'static>>,
    slots: usize,
}

impl CompiledLocator {
    /// Compile dotted field and array-index paths into an owned trie.
    #[must_use]
    pub fn new(paths: &[&str]) -> Self {
        let mut arena = vec![TrieNode::empty()];
        for (slot, path) in paths.iter().enumerate() {
            let mut components = Vec::new();
            parse_simd_ref_into(path, &mut components);
            let mut current = 0usize;
            for component in components {
                current = match component {
                    PathComponentRef::Field(name) => {
                        let existing = arena[current]
                            .fields
                            .iter()
                            .find_map(|(candidate, id)| (candidate == name).then_some(*id));
                        existing.unwrap_or_else(|| {
                            let id = arena.len();
                            arena.push(TrieNode::empty());
                            arena[current]
                                .fields
                                .push((Cow::Owned(name.to_owned()), id));
                            id
                        })
                    }
                    PathComponentRef::ArrayIndex(index) => {
                        let existing = arena[current]
                            .indices
                            .iter()
                            .find_map(|(candidate, id)| (*candidate == index).then_some(*id));
                        existing.unwrap_or_else(|| {
                            let id = arena.len();
                            arena.push(TrieNode::empty());
                            arena[current].indices.push((index, id));
                            id
                        })
                    }
                };
            }
            arena[current].terminals.push(slot);
        }
        Self {
            arena,
            slots: paths.len(),
        }
    }

    /// Return the number of result slots in the compiled projection.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.slots
    }

    /// Return whether this projection contains no paths.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.slots == 0
    }

    /// Locate all compiled paths in one shared traversal.
    ///
    /// The returned vector is aligned with the paths passed to [`Self::new`].
    ///
    /// # Errors
    /// Returns [`DsonError::ParseError`] on malformed source.
    pub fn locate<'a>(&self, json: &'a str) -> Result<Vec<Option<Located<'a>>>> {
        let mut out = vec![None; self.slots];
        let bytes = json.as_bytes();
        let root_start = skip_ws(bytes, 0);
        if root_start < bytes.len() {
            walk_trie(bytes, root_start, 0, &self.arena, &mut out)?;
        }
        Ok(out)
    }
}

/// Locate **many paths** in a single traversal, sharing common prefixes via a
/// path trie.
///
/// The multi-path form of [`locate`]: paths may be nested (`a.b.c`) and use
/// array indices (`xs[2]`). Returns a vec aligned with `paths` (`None` for
/// absent). One JSON walk visits each shared subtree once, so extracting many
/// fields from a record is far cheaper than one `locate` per path.
///
/// # Errors
/// Returns [`DsonError::ParseError`] on malformed source.
pub fn locate_trie<'a>(json: &'a str, paths: &[&str]) -> Result<Vec<Option<Located<'a>>>> {
    let mut arena = vec![TrieNode::empty()];
    let mut parsed = Vec::with_capacity(paths.len());
    for path in paths {
        let mut components = Vec::new();
        parse_simd_ref_into(path, &mut components);
        parsed.push(components);
    }
    for (slot, components) in parsed.iter().enumerate() {
        let mut current = 0usize;
        for component in components.iter().copied() {
            current = match component {
                PathComponentRef::Field(name) => {
                    let existing = arena[current]
                        .fields
                        .iter()
                        .find_map(|(candidate, id)| (candidate.as_ref() == name).then_some(*id));
                    existing.unwrap_or_else(|| {
                        let id = arena.len();
                        arena.push(TrieNode::empty());
                        arena[current].fields.push((Cow::Borrowed(name), id));
                        id
                    })
                }
                PathComponentRef::ArrayIndex(index) => {
                    let existing = arena[current]
                        .indices
                        .iter()
                        .find_map(|(candidate, id)| (*candidate == index).then_some(*id));
                    existing.unwrap_or_else(|| {
                        let id = arena.len();
                        arena.push(TrieNode::empty());
                        arena[current].indices.push((index, id));
                        id
                    })
                }
            };
        }
        arena[current].terminals.push(slot);
    }

    let mut out = vec![None; paths.len()];
    let bytes = json.as_bytes();
    let root_start = skip_ws(bytes, 0);
    if root_start < bytes.len() {
        walk_trie(bytes, root_start, 0, &arena, &mut out)?;
    }
    Ok(out)
}

/// Visit the value at `vs` against trie node `node_id`, recording terminals and
/// descending into matching object fields / array indices.
fn walk_trie<'a>(
    b: &'a [u8],
    vs: usize,
    node_id: usize,
    arena: &[TrieNode<'_>],
    out: &mut Vec<Option<Located<'a>>>,
) -> Result<()> {
    if !arena[node_id].terminals.is_empty() {
        let ve = scan_value(b, vs)?;
        let loc = Located {
            span: ByteSpan { start: vs, end: ve },
            decoded: decode_located(b, vs, ve)?,
        };
        for &slot in &arena[node_id].terminals {
            out[slot] = Some(loc.clone());
        }
    }
    let start = skip_ws(b, vs);
    if start >= b.len() {
        return Ok(());
    }
    if !arena[node_id].fields.is_empty() && b[start] == b'{' {
        walk_trie_object(b, start, node_id, arena, out)?;
    } else if !arena[node_id].indices.is_empty() && b[start] == b'[' {
        walk_trie_array(b, start, node_id, arena, out)?;
    }
    Ok(())
}

/// Scan an object once, recursing into every trie field-child that matches a key.
fn walk_trie_object<'a>(
    b: &'a [u8],
    obj_start: usize,
    node_id: usize,
    arena: &[TrieNode<'_>],
    out: &mut Vec<Option<Located<'a>>>,
) -> Result<()> {
    let mut j = obj_start + 1;
    loop {
        j = skip_ws(b, j);
        match b.get(j) {
            None => {
                return Err(DsonError::ParseError(
                    "unterminated object in JSON source".to_string(),
                ));
            }
            Some(b'"') => {}
            _ => break,
        }
        let (key, after_key) = read_key(b, j)?;
        j = skip_ws(b, after_key);
        if b.get(j) != Some(&b':') {
            return Err(DsonError::ParseError(
                "missing ':' after object key".to_string(),
            ));
        }
        j = skip_ws(b, j + 1);
        let vs = j;
        let ve = scan_value(b, vs)?;
        for (name, child) in &arena[node_id].fields {
            if name.as_ref() == key.as_ref() {
                walk_trie(b, vs, *child, arena, out)?;
            }
        }
        j = skip_ws(b, ve);
        match b.get(j) {
            Some(b',') => j += 1,
            _ => break,
        }
    }
    Ok(())
}

/// Scan an array once, recursing into every trie index-child that matches.
fn walk_trie_array<'a>(
    b: &'a [u8],
    arr_start: usize,
    node_id: usize,
    arena: &[TrieNode<'_>],
    out: &mut Vec<Option<Located<'a>>>,
) -> Result<()> {
    let mut j = arr_start + 1;
    let mut k = 0usize;
    loop {
        j = skip_ws(b, j);
        match b.get(j) {
            None => {
                return Err(DsonError::ParseError(
                    "unterminated array in JSON source".to_string(),
                ));
            }
            Some(b']') => break,
            Some(_) => {}
        }
        let vs = j;
        let ve = scan_value(b, vs)?;
        for &(index, child) in &arena[node_id].indices {
            if index == k {
                walk_trie(b, vs, child, arena, out)?;
            }
        }
        j = skip_ws(b, ve);
        k += 1;
        match b.get(j) {
            Some(b',') => j += 1,
            _ => break,
        }
    }
    Ok(())
}

/// Advance past JSON whitespace (space, tab, newline, carriage return).
#[inline]
const fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// Scan a string starting at the opening quote `b[i] == b'"'`; return the index
/// one past the closing quote.
fn scan_string(b: &[u8], i: usize) -> Result<usize> {
    debug_assert_eq!(b[i], b'"');
    let mut j = i + 1;
    loop {
        // Short-string fast path: a tiny inline window handles the many small
        // keys/values in typical JSON without paying `memchr`'s setup cost
        // (which otherwise loses to a plain byte loop on <~16-byte strings).
        let window_end = (j + 16).min(b.len());
        while j < window_end {
            match b[j] {
                b'"' => return Ok(j + 1),
                b'\\' => {
                    if j + 1 >= b.len() {
                        return Err(unterminated_string());
                    }
                    j += 2;
                }
                _ => j += 1,
            }
        }
        if j >= b.len() {
            break;
        }
        // Long tail: SIMD-jump to the next quote-or-backslash. String contents
        // are the largest non-structural runs in real JSON, so this is where a
        // long-string scan spends its time. `\uXXXX` needs no special case — its
        // hex digits are ordinary bytes once the backslash is skipped.
        let Some(rel) = memchr2(b'"', b'\\', &b[j..]) else {
            break;
        };
        let k = j + rel;
        if b[k] == b'"' {
            return Ok(k + 1);
        }
        if k + 1 >= b.len() {
            break;
        }
        j = k + 2;
    }
    Err(unterminated_string())
}

/// The error returned when a JSON string in the source has no closing quote.
fn unterminated_string() -> DsonError {
    DsonError::ParseError("unterminated string in JSON source".to_string())
}

/// Scan a complete value starting at `b[i]` (first non-whitespace byte of the
/// value); return the index one past its last byte.
fn scan_value(b: &[u8], i: usize) -> Result<usize> {
    match b[i] {
        b'"' => scan_string(b, i),
        b'{' | b'[' => scan_container(b, i),
        _ => Ok(scan_primitive(b, i)),
    }
}

/// Scan a primitive (number, `true`, `false`, `null`) to its end: up to the
/// next structural delimiter or whitespace.
const fn scan_primitive(b: &[u8], i: usize) -> usize {
    let mut j = i;
    while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
        j += 1;
    }
    j
}

/// Scan a balanced container (`{…}` or `[…]`) starting at `b[i]`; return the
/// index one past the matching close. Nesting is tracked across both bracket
/// kinds and strings are skipped, which is correct for well-formed JSON.
fn scan_container(b: &[u8], i: usize) -> Result<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while j < b.len() {
        match b[j] {
            b'"' => j = scan_string(b, j)?,
            b'{' | b'[' => {
                depth += 1;
                j += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Ok(j);
                }
            }
            _ => j += 1,
        }
    }
    Err(DsonError::ParseError(
        "unterminated container in JSON source".to_string(),
    ))
}

/// Read an object key starting at the opening quote `b[i] == b'"'`; return the
/// decoded key and the index one past the closing quote. The common
/// escape-free case borrows the source with no allocation.
fn read_key(b: &[u8], i: usize) -> Result<(Cow<'_, str>, usize)> {
    let end = scan_string(b, i)?;
    let inner = &b[i + 1..end - 1];
    if inner.contains(&b'\\') {
        Ok((Cow::Owned(decode_string(inner)?), end))
    } else {
        let s = std::str::from_utf8(inner)
            .map_err(|_| DsonError::ParseError("invalid UTF-8 in JSON key".to_string()))?;
        Ok((Cow::Borrowed(s), end))
    }
}

/// Decode the escape sequences in the (already delimiter-stripped) contents of a
/// JSON string. Only used on the rare key that actually contains a backslash.
fn decode_string(inner: &[u8]) -> Result<String> {
    let mut out = Vec::with_capacity(inner.len());
    let mut j = 0;
    while j < inner.len() {
        if inner[j] == b'\\' {
            j += 1;
            let esc = *inner
                .get(j)
                .ok_or_else(|| DsonError::ParseError("dangling escape in JSON key".to_string()))?;
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'u' => {
                    let hex = inner.get(j + 1..j + 5).ok_or_else(|| {
                        DsonError::ParseError("truncated \\u escape in JSON key".to_string())
                    })?;
                    let hex = std::str::from_utf8(hex).map_err(|_| {
                        DsonError::ParseError("invalid \\u escape in JSON key".to_string())
                    })?;
                    let cp = u32::from_str_radix(hex, 16).map_err(|_| {
                        DsonError::ParseError("invalid \\u escape in JSON key".to_string())
                    })?;
                    let ch = char::from_u32(cp).ok_or_else(|| {
                        DsonError::ParseError("invalid code point in JSON key".to_string())
                    })?;
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    j += 4;
                }
                other => out.push(other),
            }
        } else {
            out.push(inner[j]);
        }
        j += 1;
    }
    String::from_utf8(out)
        .map_err(|_| DsonError::ParseError("invalid UTF-8 in JSON key".to_string()))
}

/// Enter an object at `b[pos]` and return the position of the value for `name`,
/// or `Ok(None)` if `pos` is not an object or the field is absent.
fn enter_field(b: &[u8], pos: usize, name: &str) -> Result<Option<usize>> {
    let start = skip_ws(b, pos);
    if start >= b.len() || b[start] != b'{' {
        return Ok(None);
    }
    let mut j = start + 1;
    loop {
        j = skip_ws(b, j);
        match b.get(j) {
            None => {
                return Err(DsonError::ParseError(
                    "unterminated object in JSON source".to_string(),
                ));
            }
            Some(b'"') => {}
            // `}` (end of object) or any non-key byte: field is absent.
            _ => return Ok(None),
        }

        let (key, after_key) = read_key(b, j)?;
        j = skip_ws(b, after_key);
        if b.get(j) != Some(&b':') {
            return Err(DsonError::ParseError(
                "missing ':' after object key".to_string(),
            ));
        }
        j = skip_ws(b, j + 1);

        if key.as_ref() == name {
            return Ok(Some(j));
        }

        j = scan_value(b, j)?;
        j = skip_ws(b, j);
        match b.get(j) {
            Some(b',') => j += 1,
            // `}` (end of object) or anything else: field not found.
            _ => return Ok(None),
        }
    }
}

/// Enter an array at `b[pos]` and return the position of element `index`, or
/// `Ok(None)` if `pos` is not an array or the index is out of bounds.
fn enter_index(b: &[u8], pos: usize, index: usize) -> Result<Option<usize>> {
    let start = skip_ws(b, pos);
    if start >= b.len() || b[start] != b'[' {
        return Ok(None);
    }
    let mut j = start + 1;
    let mut k = 0usize;
    loop {
        j = skip_ws(b, j);
        match b.get(j) {
            None => {
                return Err(DsonError::ParseError(
                    "unterminated array in JSON source".to_string(),
                ));
            }
            Some(b']') => return Ok(None),
            Some(_) => {}
        }

        if k == index {
            return Ok(Some(j));
        }

        j = scan_value(b, j)?;
        j = skip_ws(b, j);
        match b.get(j) {
            Some(b',') => {
                j += 1;
                k += 1;
            }
            // `]` (end of array) or anything else: index out of bounds.
            _ => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every located span must obey the model invariant `start < end <= len`
    /// and slice cleanly on a char boundary.
    fn assert_invariant(json: &str, span: ByteSpan) {
        assert!(span.start < span.end, "start < end for {span:?}");
        assert!(span.end <= json.len(), "end <= len for {span:?}");
        // Will panic if not on a char boundary.
        let _ = span.slice(json);
    }

    #[test]
    fn scalar_fields() {
        let json = r#"{"a": 1, "b": "xy", "c": true, "d": null}"#;
        for (path, expected) in [("a", "1"), ("b", r#""xy""#), ("c", "true"), ("d", "null")] {
            let span = value_span(json, path).unwrap().unwrap();
            assert_eq!(span.slice(json), expected, "path {path}");
            assert_invariant(json, span);
        }
    }

    #[test]
    fn locate_returns_span_and_decoded_both() {
        let json = r#"{"s": "a\"b", "n": 42, "t": true, "z": null, "o": {"k": 1}, "arr": [1,2]}"#;
        // String: raw span keeps quotes/escapes; decoded is the unescaped content.
        let s = locate(json, "s").unwrap().unwrap();
        assert_eq!(s.span.slice(json), r#""a\"b""#);
        assert_eq!(s.decoded.as_deref(), Some("a\"b"));
        assert_ne!(s.span.slice(json), s.decoded.as_deref().unwrap()); // "Both" differ
        // Number / bool / null: decoded == verbatim token == raw slice.
        for (path, tok) in [("n", "42"), ("t", "true"), ("z", "null")] {
            let l = locate(json, path).unwrap().unwrap();
            assert_eq!(l.decoded.as_deref(), Some(tok));
            assert_eq!(l.span.slice(json), tok);
        }
        // Containers: decoded is None; raw span holds the bytes.
        let o = locate(json, "o").unwrap().unwrap();
        assert_eq!(o.decoded, None);
        assert_eq!(o.span.slice(json), r#"{"k": 1}"#);
        let arr = locate(json, "arr").unwrap().unwrap();
        assert_eq!(arr.decoded, None);
        assert_eq!(arr.span.slice(json), "[1,2]");
    }

    #[test]
    fn locate_span_matches_value_span() {
        let json = r#"{"user": {"id": 42, "name": "a\tb"}, "xs": [1, 2, 3]}"#;
        for path in ["user.id", "user.name", "xs[1]", "user"] {
            let via_locate = locate(json, path).unwrap().unwrap().span;
            let via_span = value_span(json, path).unwrap().unwrap();
            assert_eq!(via_locate, via_span, "span mismatch for {path}");
        }
    }

    #[test]
    fn locate_decoded_borrows_when_escape_free() {
        // No escapes ⇒ decoded borrows the source (no allocation).
        let json = r#"{"s": "plain"}"#;
        let l = locate(json, "s").unwrap().unwrap();
        assert!(matches!(l.decoded, Some(std::borrow::Cow::Borrowed(_))));
        // Escapes ⇒ owned decode.
        let json2 = r#"{"s": "a\nb"}"#;
        let l2 = locate(json2, "s").unwrap().unwrap();
        assert_eq!(l2.decoded.as_deref(), Some("a\nb"));
        assert!(matches!(l2.decoded, Some(std::borrow::Cow::Owned(_))));
    }

    #[test]
    fn locate_missing_path_is_none() {
        let json = r#"{"a": {"b": 1}}"#;
        assert!(locate(json, "zzz").unwrap().is_none());
        assert!(locate(json, "a.b.c").unwrap().is_none());
    }

    #[test]
    fn locate_trie_matches_individual_arbitrary_depth() {
        let json = r#"{"a": {"b": {"c": 7}}, "xs": [{"k": 1}, {"k": 2}], "top": "hi"}"#;
        let paths = [
            "a.b.c",   // deep nested
            "a.b",     // prefix of the above (shared subtree)
            "xs[1].k", // through an array
            "xs[0]",   // whole array element
            "top",     // shallow string
            "missing", // absent
            "a.b.c",   // duplicate path
        ];
        let got = locate_trie(json, &paths).unwrap();
        assert_eq!(got.len(), paths.len());
        for (i, p) in paths.iter().enumerate() {
            assert_eq!(got[i], locate(json, p).unwrap(), "path {p} (slot {i})");
        }
        assert_eq!(got[0], got[6], "duplicate path resolves identically");
        assert_eq!(got[5], None);
        assert_eq!(got[0].as_ref().unwrap().decoded.as_deref(), Some("7"));
    }

    #[test]
    fn compiled_locator_reuses_an_owned_trie_across_documents() {
        let paths = [
            "event.kind",
            "event.payload.value",
            "items[1].name",
            "missing",
        ];
        let locator = CompiledLocator::new(&paths);
        assert_eq!(locator.len(), paths.len());
        assert!(!locator.is_empty());

        for (json, expected) in [
            (
                r#"{"event":{"kind":"first","payload":{"value":7}},"items":[{"name":"a"},{"name":"b"}]}"#,
                [Some("first"), Some("7"), Some("b"), None],
            ),
            (
                r#"{"event":{"kind":"second","payload":{"value":9}},"items":[{"name":"c"},{"name":"d"}]}"#,
                [Some("second"), Some("9"), Some("d"), None],
            ),
        ] {
            let located = locator.locate(json).unwrap();
            let decoded = located
                .iter()
                .map(|value| value.as_ref().and_then(|value| value.decoded.as_deref()))
                .collect::<Vec<_>>();
            assert_eq!(decoded, expected);
            assert_eq!(located, locate_trie(json, &paths).unwrap());
        }
    }

    #[test]
    fn nested_object_and_container_spans() {
        let json = r#"{"outer": {"inner": 42}}"#;
        let inner = value_span(json, "outer.inner").unwrap().unwrap();
        assert_eq!(inner.slice(json), "42");
        let outer = value_span(json, "outer").unwrap().unwrap();
        assert_eq!(outer.slice(json), r#"{"inner": 42}"#);
        assert_invariant(json, inner);
        assert_invariant(json, outer);
    }

    #[test]
    fn array_elements_and_whole_array() {
        let json = r#"{"arr": [10, 20, 30]}"#;
        assert_eq!(
            value_span(json, "arr[0]").unwrap().unwrap().slice(json),
            "10"
        );
        assert_eq!(
            value_span(json, "arr[1]").unwrap().unwrap().slice(json),
            "20"
        );
        assert_eq!(
            value_span(json, "arr[2]").unwrap().unwrap().slice(json),
            "30"
        );
        assert_eq!(
            value_span(json, "arr").unwrap().unwrap().slice(json),
            "[10, 20, 30]"
        );
        assert!(value_span(json, "arr[3]").unwrap().is_none());
    }

    #[test]
    fn array_of_objects_nesting_is_balanced() {
        // The inner `}` must not prematurely close the outer array scan.
        let json = r#"{"xs": [{"k": 1}, {"k": 2}], "after": 9}"#;
        assert_eq!(
            value_span(json, "xs[1]").unwrap().unwrap().slice(json),
            r#"{"k": 2}"#
        );
        assert_eq!(
            value_span(json, "xs[1].k").unwrap().unwrap().slice(json),
            "2"
        );
        // Field after the array still resolves — proves the array span ended right.
        assert_eq!(value_span(json, "after").unwrap().unwrap().slice(json), "9");
    }

    #[test]
    fn whitespace_is_excluded() {
        let json = "{ \"a\" :   123 ,  \"b\" : 4 }";
        let a = value_span(json, "a").unwrap().unwrap();
        assert_eq!(a.slice(json), "123");
        assert_invariant(json, a);
    }

    #[test]
    fn offsets_are_bytes_not_chars() {
        // A multi-byte value precedes "n". If offsets were char-based, the start
        // of "n" would be wrong. This is the mutation guard against char offsets.
        let json = r#"{"s": "世界🌏", "n": 7}"#;
        let n = value_span(json, "n").unwrap().unwrap();
        assert_eq!(n.slice(json), "7");
        // The byte offset must sit past the multi-byte string's bytes.
        let char_len_prefix = r#"{"s": "世界🌏", "n": "#.chars().count();
        assert!(
            n.start > char_len_prefix,
            "byte start {} must exceed char count {}",
            n.start,
            char_len_prefix
        );
        assert_invariant(json, n);
    }

    #[test]
    fn value_string_with_escaped_quote_is_not_truncated() {
        let json = r#"{"s": "a\"b\\c"}"#;
        let s = value_span(json, "s").unwrap().unwrap();
        assert_eq!(s.slice(json), r#""a\"b\\c""#);
        assert_invariant(json, s);
    }

    #[test]
    fn escaped_key_is_matched_by_decoded_name() {
        // Key "ab" written with a \u escape for 'b'.
        let json = r#"{"ab": 5}"#;
        let span = value_span(json, "ab").unwrap().unwrap();
        assert_eq!(span.slice(json), "5");
    }

    #[test]
    fn missing_paths_return_none() {
        let json = r#"{"a": {"b": 1}}"#;
        assert!(value_span(json, "z").unwrap().is_none());
        assert!(value_span(json, "a.z").unwrap().is_none());
        assert!(value_span(json, "a[0]").unwrap().is_none()); // object, not array
        assert!(value_span(json, "a.b.c").unwrap().is_none()); // scalar, not object
    }

    #[test]
    fn empty_path_selects_root() {
        let json = r#"  {"a": 1}  "#;
        let root = value_span(json, "").unwrap().unwrap();
        assert_eq!(root.slice(json), r#"{"a": 1}"#);
    }

    #[test]
    fn malformed_source_along_path_errors() {
        let json = r#"{"a": "unterminated"#;
        assert!(value_span(json, "a").is_err());
    }

    #[test]
    fn consistent_with_tape_resolution() {
        // The span text, parsed on its own, must equal what the tape extracts.
        use crate::DsonTape;
        let json = r#"{"user": {"id": 42, "name": "ada"}, "xs": [1, 2, 3]}"#;
        let tape = DsonTape::parse(json).unwrap();
        for path in ["user.id", "user.name", "xs[2]"] {
            let idx = tape.resolve_path(path).unwrap().unwrap();
            let extracted = tape.extract_value_simd(idx).unwrap();
            let span = value_span(json, path).unwrap().unwrap();
            let text = span.slice(json);
            match extracted {
                crate::SimdValue::Number(n) => assert_eq!(text, n),
                crate::SimdValue::String(s) => assert_eq!(text, format!("\"{s}\"")),
                other => panic!("unexpected {other:?} for {path}"),
            }
        }
    }
}
