// SPDX-License-Identifier: MIT OR Apache-2.0
//! A read-only follower of a [`DirectoryLedger`](crate::DirectoryLedger) directory.
//!
//! Several devices each write their own fenced ledger and read everyone else's. Reading
//! another device's ledger through `DirectoryLedger::open` was wrong on two counts: `open`
//! creates directories and opens `lock` for writing, so it fails on a read-only mount (a
//! replica, a staging host), and every read took that ledger's exclusive `flock`, so a
//! reader contended with the ledger's own writer.
//!
//! A [`LedgerReader`] writes nothing and takes no lock. That is safe because a committed
//! record is published by an atomic hard link of a complete, synced file and is never
//! modified afterwards: a reader either sees the whole record or no file at all. Every
//! record read is framing- and content-root-checked, exactly as the writer's reads are.
//!
//! A reader has no append, fence-claim or sync method, so holding one cannot write the
//! ledger it follows.

use crate::{Cursor, Error, RECORD_SUFFIX, Record, numbered_entries, read_record, record_name};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Read-only, lock-free view of a directory ledger that some other process writes.
#[derive(Debug)]
pub struct LedgerReader {
    root: PathBuf,
    /// Last head seen; the next look starts here and probes one successor at a time.
    head: Mutex<Option<u64>>,
}

impl LedgerReader {
    /// Follow the ledger at `root`. Nothing is created or written.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if `root/records` cannot be read (missing: not a ledger, or one that
    /// was never opened by a writer); [`Error::Corrupt`] if the record sequence is not
    /// contiguous from one.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, Error> {
        let reader = Self {
            root: root.as_ref().to_path_buf(),
            head: Mutex::new(None),
        };
        reader.head()?;
        Ok(reader)
    }

    /// The directory followed.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn records(&self) -> PathBuf {
        self.root.join("records")
    }

    /// The committed head now. From the last head seen this costs one `stat` per new
    /// record plus one; if the last head seen is gone (the directory was replaced by a
    /// rewrite) the sequence is listed again in full.
    ///
    /// # Errors
    ///
    /// As [`LedgerReader::open`].
    pub fn head(&self) -> Result<Cursor, Error> {
        let records = self.records();
        let mut slot = self
            .head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut head = match *slot {
            Some(h) if h == 0 || records.join(record_name(Cursor(h))).exists() => h,
            _ => numbered_entries(&records, RECORD_SUFFIX)?
                .last()
                .copied()
                .unwrap_or(0),
        };
        while records.join(record_name(Cursor(head + 1))).exists() {
            head += 1;
        }
        *slot = Some(head);
        drop(slot);
        Ok(Cursor(head))
    }

    /// The verified record at `cursor`, or `None` past the head. A follower keeps the
    /// content root of the last record it consumed and compares it here to learn whether
    /// the ledger was rewritten under it (same cursor, different record).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the record fails its framing or content-root check.
    pub fn record(&self, cursor: Cursor) -> Result<Option<Record>, Error> {
        if cursor.0 == 0 {
            return Ok(None);
        }
        let path = self.records().join(record_name(cursor));
        match read_record(&path, cursor) {
            Ok(record) => Ok(Some(record)),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Verified records after `after`, at most `limit`, in cursor order. Stops at the
    /// first cursor with no record, so a record being published concurrently is either
    /// included whole or left for the next call.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] for a record that fails its check.
    pub fn read_after(&self, after: Cursor, limit: usize) -> Result<Vec<Record>, Error> {
        let mut out = Vec::new();
        let mut cursor = after.0.saturating_add(1);
        while out.len() < limit {
            match self.record(Cursor(cursor))? {
                Some(record) => out.push(record),
                None => break,
            }
            cursor += 1;
        }
        if let Some(last) = out.last() {
            let mut slot = self
                .head
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_none_or(|h| h < last.cursor.0) {
                *slot = Some(last.cursor.0);
            }
        }
        Ok(out)
    }

    /// Visit every record after `after`, a window of [`crate::REPLAY_WINDOW`] at a time.
    /// Returns the cursor of the last record visited, or `after` if none.
    ///
    /// # Errors
    ///
    /// As [`LedgerReader::read_after`], or the first error `visit` returns.
    pub fn replay_from(
        &self,
        after: Cursor,
        visit: &mut dyn FnMut(Record) -> Result<(), Error>,
    ) -> Result<Cursor, Error> {
        let mut last = after;
        loop {
            let window = self.read_after(last, crate::REPLAY_WINDOW)?;
            let full = window.len() == crate::REPLAY_WINDOW;
            for record in window {
                last = record.cursor;
                visit(record)?;
            }
            if !full {
                return Ok(last);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DirectoryLedger, Fence, LedgerStore};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NONCE: AtomicU64 = AtomicU64::new(1);

    fn path(label: &str) -> PathBuf {
        let n = NONCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "fionn-ledger-reader-{label}-{}-{n}",
            std::process::id()
        ))
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.push((p.clone(), Vec::new()));
                    stack.push(p);
                } else {
                    out.push((p.clone(), fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    /// The reader follows a live writer from its last cursor, sees new records, and
    /// changes nothing in the directory it reads.
    #[test]
    fn follows_a_writer_without_writing() {
        let root = path("follow");
        let writer = DirectoryLedger::open(&root).unwrap();
        let fence = writer.claim_fence(Fence(0)).unwrap();
        writer.compare_and_append(Cursor(0), fence, b"a").unwrap();
        writer.compare_and_append(Cursor(1), fence, b"b").unwrap();
        // Let the writer's background sweep settle so only the reader could change things.
        while writer.verification() == crate::Verification::Pending {
            std::thread::yield_now();
        }
        let before = snapshot(&root);

        let reader = LedgerReader::open(&root).unwrap();
        assert_eq!(reader.head().unwrap(), Cursor(2));
        let mut seen = Vec::new();
        let last = reader
            .replay_from(Cursor(0), &mut |r| {
                seen.push(r.payload);
                Ok(())
            })
            .unwrap();
        assert_eq!(last, Cursor(2));
        assert_eq!(seen, vec![b"a".to_vec(), b"b".to_vec()]);
        assert_eq!(snapshot(&root), before, "a reader writes nothing");

        writer.compare_and_append(Cursor(2), fence, b"c").unwrap();
        let more = reader.read_after(last, 10).unwrap();
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].payload, b"c");
        assert_eq!(reader.head().unwrap(), Cursor(3));
        assert_eq!(reader.record(Cursor(9)).unwrap(), None);
        fs::remove_dir_all(&root).ok();
    }

    /// A read-only directory can be followed (`DirectoryLedger::open` cannot: it opens
    /// `lock` for writing).
    #[cfg(unix)]
    #[test]
    fn reads_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = path("ro");
        {
            let writer = DirectoryLedger::open(&root).unwrap();
            let fence = writer.claim_fence(Fence(0)).unwrap();
            writer.compare_and_append(Cursor(0), fence, b"x").unwrap();
            while writer.verification() == crate::Verification::Pending {
                std::thread::yield_now();
            }
        }
        fs::remove_file(root.join("lock")).ok();
        let set = |mode| {
            for d in [
                root.join("records"),
                root.join("fences"),
                root.join("staging"),
                root.clone(),
            ] {
                fs::set_permissions(&d, fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        set(0o555);
        let reader = LedgerReader::open(&root).unwrap();
        assert_eq!(reader.read_after(Cursor(0), 10).unwrap()[0].payload, b"x");
        set(0o755);
        fs::remove_dir_all(&root).ok();
    }

    /// A rewrite that replaces the directory with fewer records is detected: the head
    /// drops, and the record at an old cursor has a different content root.
    #[test]
    fn detects_a_rewrite() {
        let root = path("rewrite");
        {
            let w = DirectoryLedger::open(&root).unwrap();
            let f = w.claim_fence(Fence(0)).unwrap();
            w.compare_and_append(Cursor(0), f, b"secret").unwrap();
            w.compare_and_append(Cursor(1), f, b"kept").unwrap();
        }
        let reader = LedgerReader::open(&root).unwrap();
        assert_eq!(reader.head().unwrap(), Cursor(2));
        let first = reader.record(Cursor(1)).unwrap().unwrap().content_root;
        fs::remove_dir_all(&root).unwrap();
        {
            let w = DirectoryLedger::open(&root).unwrap();
            let f = w.claim_fence(Fence(0)).unwrap();
            w.compare_and_append(Cursor(0), f, b"kept").unwrap();
        }
        assert_eq!(reader.head().unwrap(), Cursor(1));
        assert_eq!(reader.record(Cursor(2)).unwrap(), None);
        assert_ne!(
            reader.record(Cursor(1)).unwrap().unwrap().content_root,
            first
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_ledger_is_an_error() {
        assert!(matches!(
            LedgerReader::open(path("missing")),
            Err(Error::Io(_))
        ));
    }
}
