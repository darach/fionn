// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Durable, fenced compare-and-append over opaque records.
//!
//! This crate owns ledger mechanism, not service policy. [`LedgerStore`] is the
//! provider boundary. [`DirectoryLedger`] is the local implementation. The
//! [`object::ObjectLedger`] refinement uses one conditional mutable head and
//! immutable content-addressed records. Both admit only committed, verified
//! records to replay; staging or orphan residue is never authority.

pub mod conformance;
pub mod object;
mod reader;

pub use reader::LedgerReader;

use fionn_cas::{Sha256Scheme, content_root};
use fs2::FileExt;
use std::fmt::{Display, Formatter};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const MAGIC: &[u8; 8] = b"FIONNLD1";
const HEADER_LEN: usize = 64;
const RECORD_SUFFIX: &str = ".record";
const FENCE_SUFFIX: &str = ".fence";
static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

/// A monotonic committed record position. Zero denotes an empty ledger.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor(pub u64);

/// A monotonic writer generation. Only the current fence may append.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fence(pub u64);

/// One verified committed record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Position assigned by successful compare-and-append.
    pub cursor: Cursor,
    /// Writer generation that committed the record.
    pub fence: Fence,
    /// Content root of the opaque payload.
    pub content_root: [u8; 32],
    /// Opaque caller-owned bytes.
    pub payload: Vec<u8>,
}

/// Durable evidence returned after an append is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendReceipt {
    /// Newly committed position.
    pub cursor: Cursor,
    /// Fence under which the append committed.
    pub fence: Fence,
    /// Content root of the committed payload.
    pub content_root: [u8; 32],
}

/// Provider-neutral fenced ledger operations.
pub trait LedgerStore: Send + Sync {
    /// Read the current committed position.
    ///
    /// # Errors
    ///
    /// Returns an error if durable state cannot be read or is corrupt.
    fn head(&self) -> Result<Cursor, Error>;

    /// Read the current writer fence.
    ///
    /// # Errors
    ///
    /// Returns an error if durable state cannot be read or is corrupt.
    fn current_fence(&self) -> Result<Fence, Error>;

    /// Advance the writer fence if `expected` is still current.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FenceConflict`] if another claimant won, or an I/O or
    /// corruption error if the durable claim cannot be published.
    fn claim_fence(&self, expected: Fence) -> Result<Fence, Error>;

    /// Append `payload` only if both the cursor and writer fence still match.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CursorConflict`] for a stale cursor,
    /// [`Error::StaleFence`] for a stale writer, or an I/O or corruption error
    /// if the record cannot be durably published.
    fn compare_and_append(
        &self,
        expected: Cursor,
        fence: Fence,
        payload: &[u8],
    ) -> Result<AppendReceipt, Error>;

    /// Replay all verified records in cursor order.
    ///
    /// # Errors
    ///
    /// Returns an error if durable state cannot be read, is non-contiguous, or
    /// fails framing or content-root validation.
    fn replay(&self) -> Result<Vec<Record>, Error>;

    /// Verified records after `after`, at most `limit` of them, in cursor order.
    ///
    /// The same per-record framing and content-root validation `replay` performs, over
    /// the window asked for instead of over the whole ledger. A reader that wants the
    /// last hundred entries of a hundred-thousand-entry tape should pay for a hundred,
    /// and through `replay` it paid for all of them — on every call.
    ///
    /// The default implementation is `replay` plus a slice, which is correct for stores
    /// that cannot seek. `DirectoryLedger` overrides it.
    ///
    /// # Errors
    ///
    /// As [`LedgerStore::replay`], for the records actually read.
    fn read_after(&self, after: Cursor, limit: usize) -> Result<Vec<Record>, Error> {
        Ok(self
            .replay()?
            .into_iter()
            .filter(|r| r.cursor.0 > after.0)
            .take(limit)
            .collect())
    }

    /// Visit every verified record after `after`, in cursor order, a window at a time.
    ///
    /// `replay` returns the whole ledger as one `Vec`; this holds at most
    /// [`REPLAY_WINDOW`] records at once, so a long ledger is replayed in bounded memory.
    /// Each window is read by [`LedgerStore::read_after`] (under the store's lock where
    /// it has one), so records appended while the visit runs are included up to the
    /// head seen by the last window. Returns the cursor of the last record visited, or
    /// `after` if there were none.
    ///
    /// # Errors
    ///
    /// As [`LedgerStore::read_after`], or the first error `visit` returns.
    fn replay_from(
        &self,
        after: Cursor,
        visit: &mut dyn FnMut(Record) -> Result<(), Error>,
    ) -> Result<Cursor, Error> {
        let mut last = after;
        loop {
            let window = self.read_after(last, REPLAY_WINDOW)?;
            let full = window.len() == REPLAY_WINDOW;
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

/// Records held at once by [`LedgerStore::replay_from`].
pub const REPLAY_WINDOW: usize = 256;

/// Local filesystem implementation of [`LedgerStore`].
///
/// ## Why the positions are cached
///
/// `head` and `current_fence` were each a full directory walk, and `current_fence`
/// additionally read the *content* of every fence marker to check it against its name.
/// Both run inside `compare_and_append`, so the cost of appending one record grew with
/// the number of records already appended — quadratic over a ledger's life. On a tape of
/// 26k records and 4k fences that is ~30k directory entries plus 4k file reads for a
/// single append, which measured at ~1.3s each and made the writer the slowest thing in
/// any process using it.
///
/// The integrity those scans provide is kept, and moved to where it belongs: `open`
/// already replays and validates the whole ledger, so the positions are correct when
/// they are first cached. Afterwards they are maintained incrementally — and before any
/// cached position is trusted, one `stat` asks whether a successor exists. If another
/// process appended or claimed behind our back the successor is there, the cache is
/// dropped, and the full scan runs exactly as before. So a concurrent writer is still
/// detected; it is simply no longer assumed on every call.
///
/// ## Why no lock descriptor is held
///
/// Every operation opens `<root>/lock`, takes an exclusive `flock`, operates, and
/// closes it. The ledger keeps no descriptor between operations, so a process may hold
/// any number of ledgers open without spending a descriptor on each (KOALA-055: ~960
/// leaked lock fds in a long-lived process).
///
/// Threads sharing one `DirectoryLedger` are excluded by an in-process mutex taken
/// before the file lock. A single held descriptor did not exclude them, since `flock`
/// belongs to the open file description and every thread using it held the lock at
/// once. The mutex does not rely on per-description `flock` semantics, which some
/// filesystems (NFS, where `flock` is emulated by per-process `fcntl` locks) lack.
#[derive(Debug)]
pub struct DirectoryLedger {
    root: PathBuf,
    /// Excludes threads of this process; the file lock excludes other processes.
    operation: Mutex<()>,
    /// Last known append position. Only ever read under `with_lock`.
    head: Mutex<Option<u64>>,
    /// Last known writer fence. Only ever read under `with_lock`.
    fence: Mutex<Option<u64>>,
    /// Outcome of the full content verification, which runs in the background.
    verification: Arc<Mutex<Verification>>,
    /// How appends are made durable.
    durability: Durability,
    /// Records appended since the records directory was last synced.
    unsynced: AtomicU64,
}

/// How a [`DirectoryLedger`] makes an append durable.
///
/// An append publishes a record by writing and `fsync`ing a staged file, then
/// hard-linking it into `records/`. The link is durable only once `records/` itself is
/// synced, and that directory `fsync` is most of an append's cost (on macOS, where it is
/// `F_FULLFSYNC`, several milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// Every append is durable when it returns: the record and the directory entry
    /// naming it are both synced. The default.
    #[default]
    Full,
    /// Group commit. Each record's contents are still synced before it is linked, but
    /// the `records/` directory is synced only every `every` appends, on
    /// [`DirectoryLedger::sync`], before any fence claim, and when the ledger is
    /// dropped.
    ///
    /// An append that returned may be lost by a crash (power loss or kernel panic, not
    /// a process exit) until the next sync; its cursor is then free again and a later
    /// append reuses it. A record that survives is always complete and verified.
    /// Filesystems that journal metadata (ext4, XFS, APFS, btrfs) persist entries
    /// of one directory in order, so a crash loses a suffix; on one that does not, a
    /// crash could leave a gap that `open` reports as [`Error::Corrupt`].
    Batched {
        /// Sync the records directory after this many unsynced appends.
        every: NonZeroU32,
    },
}

impl Drop for DirectoryLedger {
    /// Make pending [`Durability::Batched`] appends durable. Errors cannot be reported
    /// from `drop`; call [`DirectoryLedger::sync`] first to see them.
    fn drop(&mut self) {
        if *self.unsynced.get_mut() > 0 {
            sync_directory(&self.records_path()).ok();
        }
    }
}

/// Whether every committed record has been read back and checked.
///
/// `open` used to do this inline: read and content-verify every record before returning.
/// That is O(the whole ledger) on every process start — 0.30s at 30k records and 176 MB,
/// growing without bound — and it was paid by a command whose job was to print ten rows.
///
/// What `open` still does synchronously is the STRUCTURAL check: the record and fence
/// sequences are contiguous, start at one, and contain nothing that is not a numbered
/// entry. That is a directory listing, it is bounded by the number of files rather than
/// their contents, and it is what catches a truncated or tampered-with *directory*.
///
/// The per-record content check — framing and Merkle content root — still happens on
/// every record anyone actually reads, in `read_record`. So a reader never trusts an
/// unverified body. What moved to the background is only the sweep over records nobody
/// asked for, and `verification()` reports how that sweep went.
///
/// The sweep runs once per record, not once per open (KOALA-062): a `verified` stamp in
/// the ledger root records how many records have passed, and `open` checks only those
/// appended since. Use [`DirectoryLedger::verify_all`] to re-check every body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Still sweeping.
    Pending,
    /// Every record read back and checked.
    Verified {
        /// Records `1..=records` have been verified, by this sweep or an earlier one.
        records: usize,
    },
    /// A record failed to read back or failed its content root.
    Failed {
        /// What went wrong, rendered.
        reason: String,
    },
}

impl DirectoryLedger {
    /// Open or initialize a directory ledger and validate committed state.
    ///
    /// # Errors
    ///
    /// Returns an error when directories or the lock cannot be opened, or when
    /// committed fence or record state is corrupt.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(root, Durability::Full)
    }

    /// Open or initialize a directory ledger with the given [`Durability`].
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with(root: impl AsRef<Path>, durability: Durability) -> Result<Self, Error> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("records")).map_err(Error::Io)?;
        fs::create_dir_all(root.join("fences")).map_err(Error::Io)?;
        fs::create_dir_all(root.join("staging")).map_err(Error::Io)?;
        let verification = Arc::new(Mutex::new(Verification::Pending));
        let ledger = Self {
            root,
            durability,
            unsynced: AtomicU64::new(0),
            operation: Mutex::new(()),
            head: Mutex::new(None),
            fence: Mutex::new(None),
            verification: Arc::clone(&verification),
        };
        // Structural, synchronous, bounded by the file COUNT: both sequences are
        // contiguous from one and hold nothing unnumbered. `head_locked` and
        // `current_fence_locked` each run `numbered_entries`, which is that check.
        let head = ledger.with_lock(|| {
            ledger.current_fence_locked()?;
            ledger.head_locked()
        })?;
        // Content, once per record for the life of the ledger. Records are immutable once
        // published, so the `verified` stamp beside them remembers how far the sweep has
        // got, and an open only checks what was appended since. If there is nothing new,
        // no thread is started at all.
        let stamped = read_stamp(&ledger.root, VERIFIED_STAMP)
            .filter(|&n| n <= head.0)
            .unwrap_or(0);
        if stamped == head.0 {
            *ledger
                .verification
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Verification::Verified {
                records: usize::try_from(head.0).unwrap_or(usize::MAX),
            };
            return Ok(ledger);
        }
        // The rest in the background. A failure is reported through `verification()`,
        // not by refusing to open — the caller may well be trying to read the ledger in
        // order to find out what went wrong with it.
        let root = ledger.root.clone();
        std::thread::Builder::new()
            .name("ledger-verify".into())
            .spawn(move || {
                let outcome = sweep(&root, stamped + 1, head.0);
                if let Ok(mut slot) = verification.lock() {
                    *slot = outcome;
                }
            })
            .ok();
        Ok(ledger)
    }

    /// Read back and check every record now, ignoring the `verified` stamp.
    ///
    /// `open` content-checks each record once and then trusts its stamp, so a record
    /// altered on disk after it was verified is caught when it is read (every read
    /// re-checks its content root), not by the next `open`. An audit that wants every
    /// body checked now calls this. The outcome is also what `verification()` reports
    /// afterwards.
    ///
    /// # Errors
    ///
    /// Returns an error if the head cannot be read; a record that fails its check is
    /// reported as [`Verification::Failed`], not as an error.
    pub fn verify_all(&self) -> Result<Verification, Error> {
        let head = self.head()?;
        let outcome = sweep(&self.root, 1, head.0);
        *self
            .verification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = outcome.clone();
        Ok(outcome)
    }

    /// How the background content verification went.
    ///
    /// `Pending` until the sweep finishes. A caller that genuinely needs every record
    /// checked before it proceeds should poll this, or call `replay`, which verifies
    /// each record it returns.
    #[must_use]
    pub fn verification(&self) -> Verification {
        self.verification
            .lock()
            .map_or(Verification::Pending, |v| v.clone())
    }

    /// Filesystem root containing committed and staging namespaces.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Run `operation` holding the ledger's exclusive lock.
    ///
    /// Threads of this process queue on the in-process mutex; the lock file is then
    /// opened, `flock`ed against other processes, and closed on return, so no
    /// descriptor outlives the operation. A poisoned mutex is recovered: it guards no
    /// data, and the on-disk state is re-validated by every operation.
    fn with_lock<T>(&self, operation: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        let _thread = self
            .operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join("lock"))
            .map_err(Error::Io)?;
        lock.lock_exclusive().map_err(Error::Io)?;
        let result = operation();
        let unlock = FileExt::unlock(&lock).map_err(Error::Io);
        match (result, unlock) {
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
            (Ok(value), Ok(())) => Ok(value),
        }
    }

    fn records_path(&self) -> PathBuf {
        self.root.join("records")
    }

    fn fences_path(&self) -> PathBuf {
        self.root.join("fences")
    }

    /// Whether a numbered entry exists one past `position` — the single `stat` that
    /// tells us whether anyone else has moved the ledger since we last looked.
    fn successor_exists(dir: &Path, name: String) -> bool {
        dir.join(name).exists()
    }

    fn current_fence_locked(&self) -> Result<Fence, Error> {
        let path = self.fences_path();
        let cached = *self.fence.lock().expect("fence cache poisoned");
        if let Some(cached) = cached
            && !Self::successor_exists(&path, fence_name(Fence(cached + 1)))
        {
            return Ok(Fence(cached));
        }
        let sequence = numbered_entries(&path, FENCE_SUFFIX)?;
        let current = sequence.last().copied().unwrap_or(0);
        // Markers are immutable once published, so each is content-checked once: the
        // `fences.verified` stamp says how many have passed, and only newer ones are
        // read. Without it every cold open read every marker, and a ledger gains one per
        // writer session. A stamp beyond the sequence is not trusted.
        let stamped = read_stamp(&self.root, FENCES_VERIFIED_STAMP)
            .filter(|&n| n <= current)
            .unwrap_or(0);
        for token in sequence.iter().filter(|&&token| token > stamped) {
            let marker = fs::read(path.join(fence_name(Fence(*token)))).map_err(Error::Io)?;
            if marker != token.to_le_bytes() {
                return Err(Error::Corrupt {
                    path: path.join(fence_name(Fence(*token))),
                    reason: "fence marker content does not match its name".into(),
                });
            }
        }
        if current > stamped {
            // Best effort: a stamp that fails to write only means a later check repeats.
            write_stamp(&self.root, FENCES_VERIFIED_STAMP, current).ok();
        }
        *self.fence.lock().expect("fence cache poisoned") = Some(current);
        Ok(Fence(current))
    }

    fn head_locked(&self) -> Result<Cursor, Error> {
        let path = self.records_path();
        let cached = *self.head.lock().expect("head cache poisoned");
        if let Some(cached) = cached
            && !Self::successor_exists(&path, record_name(Cursor(cached + 1)))
        {
            return Ok(Cursor(cached));
        }
        let sequence = numbered_entries(&path, RECORD_SUFFIX)?;
        let head = sequence.last().copied().unwrap_or(0);
        *self.head.lock().expect("head cache poisoned") = Some(head);
        Ok(Cursor(head))
    }

    fn replay_locked(&self) -> Result<Vec<Record>, Error> {
        let path = self.records_path();
        let sequence = numbered_entries(&path, RECORD_SUFFIX)?;
        sequence
            .into_iter()
            .map(|cursor| read_record(&path.join(record_name(Cursor(cursor))), Cursor(cursor)))
            .collect()
    }

    /// Publish an encoded record at `destination`, the successor of `expected`.
    ///
    /// If the hard link finds the name taken, someone committed that cursor without our
    /// lock seeing it; that is a cursor conflict, reported with the head as it now is.
    fn publish_record(
        &self,
        expected: Cursor,
        destination: &Path,
        encoded: &[u8],
    ) -> Result<(), Error> {
        let sync_now = match self.durability {
            Durability::Full => true,
            Durability::Batched { every } => {
                self.unsynced.load(Ordering::Acquire) + 1 >= u64::from(every.get())
            }
        };
        self.publish("record", destination, encoded, sync_now, || {
            match self.head_locked() {
                Ok(actual) => Error::CursorConflict { expected, actual },
                Err(error) => error,
            }
        })?;
        if sync_now {
            self.unsynced.store(0, Ordering::Release);
        } else {
            self.unsynced.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Stage `bytes` and hard-link them into place at `destination`.
    ///
    /// The hard link is the commit point and is atomic: it never replaces an existing
    /// entry. If `destination` already exists the staged copy is removed and `conflict`
    /// supplies the error, so a lost race surfaces as the matching conflict rather than
    /// as `Io(AlreadyExists)`.
    fn publish(
        &self,
        kind: &str,
        destination: &Path,
        bytes: &[u8],
        sync_destination: bool,
        conflict: impl FnOnce() -> Error,
    ) -> Result<(), Error> {
        let staging = self.root.join("staging");
        let (stage_path, mut stage_file) = loop {
            let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
            let name = format!("{kind}-{}-{nonce}", std::process::id());
            let path = staging.join(name);
            match OpenOptions::new().create_new(true).write(true).open(&path) {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(Error::Io(error)),
            }
        };
        stage_file.write_all(bytes).map_err(Error::Io)?;
        stage_file.sync_all().map_err(Error::Io)?;
        drop(stage_file);
        match fs::hard_link(&stage_path, destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                fs::remove_file(&stage_path).map_err(Error::Io)?;
                return Err(conflict());
            }
            Err(error) => {
                fs::remove_file(&stage_path).ok();
                return Err(Error::Io(error));
            }
        }
        if sync_destination {
            sync_directory(destination.parent().ok_or_else(|| Error::Corrupt {
                path: destination.to_path_buf(),
                reason: "published path has no parent".into(),
            })?)?;
        }
        // The staging directory is not synced after the removal: staging is never read
        // as ledger state, so a staged copy that reappears after a crash is harmless
        // residue. Syncing it cost a full directory fsync on every append.
        fs::remove_file(stage_path).map_err(Error::Io)
    }

    /// Make every record appended so far durable: sync the records directory if any
    /// append has not been synced yet. A no-op under [`Durability::Full`], where every
    /// append is already durable when it returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the records directory cannot be synced; the appends stay
    /// pending and a later `sync` (or drop) tries again.
    pub fn sync(&self) -> Result<(), Error> {
        self.with_lock(|| self.sync_records_locked())
    }

    fn sync_records_locked(&self) -> Result<(), Error> {
        if self.unsynced.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        sync_directory(&self.records_path())?;
        self.unsynced.store(0, Ordering::Release);
        Ok(())
    }

    /// How this ledger makes appends durable.
    #[must_use]
    pub const fn durability(&self) -> Durability {
        self.durability
    }
}

impl LedgerStore for DirectoryLedger {
    fn head(&self) -> Result<Cursor, Error> {
        self.with_lock(|| self.head_locked())
    }

    fn current_fence(&self) -> Result<Fence, Error> {
        self.with_lock(|| self.current_fence_locked())
    }

    fn claim_fence(&self, expected: Fence) -> Result<Fence, Error> {
        self.with_lock(|| {
            let actual = self.current_fence_locked()?;
            if actual != expected {
                return Err(Error::FenceConflict { expected, actual });
            }
            let claimed = Fence(expected.0.checked_add(1).ok_or(Error::FenceOverflow)?);
            let destination = self.fences_path().join(fence_name(claimed));
            // A new writer generation never stands on records that could still vanish:
            // pending appends are made durable before the claim, and the claim itself
            // is always synced, whatever the durability mode.
            self.sync_records_locked()?;
            self.publish(
                "fence",
                &destination,
                &claimed.0.to_le_bytes(),
                true,
                || match self.current_fence_locked() {
                    Ok(actual) => Error::FenceConflict { expected, actual },
                    Err(error) => error,
                },
            )?;
            *self.fence.lock().expect("fence cache poisoned") = Some(claimed.0);
            Ok(claimed)
        })
    }

    fn compare_and_append(
        &self,
        expected: Cursor,
        fence: Fence,
        payload: &[u8],
    ) -> Result<AppendReceipt, Error> {
        self.with_lock(|| {
            let current = self.current_fence_locked()?;
            if fence != current {
                return Err(Error::StaleFence {
                    supplied: fence,
                    current,
                });
            }
            let actual = self.head_locked()?;
            if actual != expected {
                return Err(Error::CursorConflict { expected, actual });
            }
            let cursor = Cursor(expected.0.checked_add(1).ok_or(Error::CursorOverflow)?);
            let (encoded, root) = encode_record(cursor, fence, payload)?;
            let destination = self.records_path().join(record_name(cursor));
            self.publish_record(expected, &destination, &encoded)?;
            *self.head.lock().expect("head cache poisoned") = Some(cursor.0);
            Ok(AppendReceipt {
                cursor,
                fence,
                content_root: root,
            })
        })
    }

    fn replay(&self) -> Result<Vec<Record>, Error> {
        self.with_lock(|| self.replay_locked())
    }

    fn read_after(&self, after: Cursor, limit: usize) -> Result<Vec<Record>, Error> {
        self.with_lock(|| {
            // One record per file, named by cursor, so the window is addressable
            // directly. No directory walk and no read of anything outside it.
            let head = self.head_locked()?.0;
            let path = self.records_path();
            let mut out = Vec::new();
            let mut cursor = after.0.saturating_add(1);
            while cursor <= head && out.len() < limit {
                out.push(read_record(
                    &path.join(record_name(Cursor(cursor))),
                    Cursor(cursor),
                )?);
                cursor += 1;
            }
            Ok(out)
        })
    }
}

/// A durable ledger error or rejected conditional operation.
#[derive(Debug)]
pub enum Error {
    /// The expected append position was no longer current.
    CursorConflict {
        /// Caller-observed position.
        expected: Cursor,
        /// Durable position at the linearization point.
        actual: Cursor,
    },
    /// The expected fence was no longer current during a claim.
    FenceConflict {
        /// Caller-observed fence.
        expected: Fence,
        /// Durable fence at the linearization point.
        actual: Fence,
    },
    /// An append supplied a fence that no longer owns the ledger.
    StaleFence {
        /// Fence supplied by the writer.
        supplied: Fence,
        /// Fence owning the ledger at the linearization point.
        current: Fence,
    },
    /// A committed file failed structural or content validation.
    Corrupt {
        /// Durable path that failed validation.
        path: PathBuf,
        /// Human-readable failed condition.
        reason: String,
    },
    /// No successor cursor can be represented.
    CursorOverflow,
    /// No successor fence can be represented.
    FenceOverflow,
    /// Filesystem operation failed.
    Io(std::io::Error),
    /// A conditional object-store adapter failed.
    ObjectStore(object::StoreError),
    /// A conditional object-store operation may have committed, but its
    /// outcome could not be recovered safely.
    IndeterminateObjectStore {
        /// Operation whose linearization point could not be established.
        operation: &'static str,
        /// Provider adapter failure that obscured the outcome.
        source: object::StoreError,
    },
    /// A committed object failed structural or content validation.
    ObjectCorrupt {
        /// Provider-neutral object key.
        key: String,
        /// Human-readable failed condition.
        reason: String,
    },
    /// Conditional head updates repeatedly lost to concurrent writers.
    Contention,
}

impl Display for Error {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CursorConflict { expected, actual } => write!(
                formatter,
                "cursor conflict: expected {}, actual {}",
                expected.0, actual.0
            ),
            Self::FenceConflict { expected, actual } => write!(
                formatter,
                "fence conflict: expected {}, actual {}",
                expected.0, actual.0
            ),
            Self::StaleFence { supplied, current } => write!(
                formatter,
                "stale fence: supplied {}, current {}",
                supplied.0, current.0
            ),
            Self::Corrupt { path, reason } => {
                write!(formatter, "corrupt ledger at {}: {reason}", path.display())
            }
            Self::CursorOverflow => formatter.write_str("ledger cursor overflow"),
            Self::FenceOverflow => formatter.write_str("ledger fence overflow"),
            Self::Io(error) => write!(formatter, "ledger I/O error: {error}"),
            Self::ObjectStore(error) => write!(formatter, "object-store error: {error}"),
            Self::IndeterminateObjectStore { operation, source } => write!(
                formatter,
                "indeterminate object-store {operation}: {source}"
            ),
            Self::ObjectCorrupt { key, reason } => {
                write!(formatter, "corrupt ledger object {key}: {reason}")
            }
            Self::Contention => formatter.write_str("ledger head remained contended"),
        }
    }
}

impl std::error::Error for Error {}

/// Read every committed record back and check it. Runs off the hot path.
///
/// Deliberately does NOT take the ledger's file lock. A record is published by atomic
/// rename, so a reader sees a given record either whole or not at all, and a record never
/// changes once published — content-addressing is the guarantee that makes this safe. A
/// verification that blocked every writer for the length of the sweep would have been the
/// same stall it was moved off the hot path to avoid.
fn verify_records(path: &Path, first: u64, last: u64) -> Result<(), Error> {
    for cursor in first..=last {
        read_record(&path.join(record_name(Cursor(cursor))), Cursor(cursor))?;
    }
    Ok(())
}

/// Content-check records `first..=last` and, if they pass, advance the stamp to `last`.
fn sweep(root: &Path, first: u64, last: u64) -> Verification {
    match verify_records(&root.join("records"), first, last) {
        Ok(()) => {
            // Best effort: a stamp that fails to write only means the next open checks
            // these records again.
            write_stamp(root, VERIFIED_STAMP, last).ok();
            Verification::Verified {
                records: usize::try_from(last).unwrap_or(usize::MAX),
            }
        }
        Err(error) => Verification::Failed {
            reason: format!("{error:?}"),
        },
    }
}

/// Name of the file recording how many records (`1..=n`) have been content-verified.
const VERIFIED_STAMP: &str = "verified";

/// Name of the file recording how many fence markers (`1..=n`) have been checked.
const FENCES_VERIFIED_STAMP: &str = "fences.verified";

/// The verified count, or `None` if there is no readable stamp.
fn read_stamp(root: &Path, name: &str) -> Option<u64> {
    let bytes = fs::read(root.join(name)).ok()?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

/// Replace the stamp atomically (stage, then rename). Concurrent sweeps may race; the
/// worst outcome is a lower count than the truth, which only costs a re-check.
fn write_stamp(root: &Path, name: &str, verified: u64) -> Result<(), Error> {
    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    let stage = root
        .join("staging")
        .join(format!("{name}-{}-{nonce}", std::process::id()));
    fs::write(&stage, verified.to_le_bytes()).map_err(Error::Io)?;
    fs::rename(&stage, root.join(name)).map_err(|error| {
        fs::remove_file(&stage).ok();
        Error::Io(error)
    })
}

fn numbered_entries(path: &Path, suffix: &str) -> Result<Vec<u64>, Error> {
    let mut sequence = Vec::new();
    for entry in fs::read_dir(path).map_err(Error::Io)? {
        let entry = entry.map_err(Error::Io)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| Error::Corrupt {
                path: entry.path(),
                reason: "entry name is not UTF-8".into(),
            })?;
        let stem = name.strip_suffix(suffix).ok_or_else(|| Error::Corrupt {
            path: entry.path(),
            reason: format!("entry does not end in {suffix}"),
        })?;
        let value = stem.parse::<u64>().map_err(|_| Error::Corrupt {
            path: entry.path(),
            reason: "entry name is not a decimal sequence number".into(),
        })?;
        sequence.push(value);
    }
    sequence.sort_unstable();
    for (index, actual) in sequence.iter().enumerate() {
        let expected = u64::try_from(index)
            .map_err(|_| Error::CursorOverflow)?
            .checked_add(1)
            .ok_or(Error::CursorOverflow)?;
        if *actual != expected {
            return Err(Error::Corrupt {
                path: path.to_path_buf(),
                reason: format!("non-contiguous sequence: expected {expected}, found {actual}"),
            });
        }
    }
    Ok(sequence)
}

fn encode_record(
    cursor: Cursor,
    fence: Fence,
    payload: &[u8],
) -> Result<(Vec<u8>, [u8; 32]), Error> {
    let root = content_root(&Sha256Scheme, [payload]).ok_or_else(|| Error::Corrupt {
        path: PathBuf::new(),
        reason: "one-leaf content root was absent".into(),
    })?;
    let length = u64::try_from(payload.len()).map_err(|_| Error::CursorOverflow)?;
    let mut encoded = Vec::with_capacity(HEADER_LEN + payload.len());
    encoded.extend_from_slice(MAGIC);
    encoded.extend_from_slice(&cursor.0.to_le_bytes());
    encoded.extend_from_slice(&fence.0.to_le_bytes());
    encoded.extend_from_slice(&length.to_le_bytes());
    encoded.extend_from_slice(&root);
    encoded.extend_from_slice(payload);
    Ok((encoded, root))
}

/// Read and verify one record.
///
/// The fixed header is read first and its length checked against the file's size, then
/// the payload is read straight into a buffer of exactly that size: one allocation, no
/// copy of the body, and a corrupt length field cannot make the reader allocate more
/// than the file holds.
fn read_record(path: &Path, expected: Cursor) -> Result<Record, Error> {
    let mut file = File::open(path).map_err(Error::Io)?;
    let size = file.metadata().map_err(Error::Io)?.len();
    let mut header = [0_u8; HEADER_LEN];
    if size < HEADER_LEN as u64 {
        return corrupt(path, "invalid or truncated record header");
    }
    file.read_exact(&mut header).map_err(Error::Io)?;
    if &header[..MAGIC.len()] != MAGIC {
        return corrupt(path, "invalid or truncated record header");
    }
    let cursor = Cursor(read_u64(&header, 8));
    let fence = Fence(read_u64(&header, 16));
    let payload_length = read_u64(&header, 24);
    if cursor != expected {
        return corrupt(path, "record cursor does not match its name");
    }
    if size.checked_sub(HEADER_LEN as u64) != Some(payload_length) {
        return corrupt(path, "record payload length does not match header");
    }
    let payload_length = usize::try_from(payload_length).map_err(|_| Error::Corrupt {
        path: path.to_path_buf(),
        reason: "payload length is not representable".into(),
    })?;
    let mut stored_root = [0_u8; 32];
    stored_root.copy_from_slice(&header[32..HEADER_LEN]);
    let mut payload = vec![0_u8; payload_length];
    file.read_exact(&mut payload).map_err(Error::Io)?;
    let actual_root = content_root(&Sha256Scheme, [&payload]).ok_or_else(|| Error::Corrupt {
        path: path.to_path_buf(),
        reason: "one-leaf content root was absent".into(),
    })?;
    if stored_root != actual_root {
        return corrupt(path, "record content root does not match payload");
    }
    Ok(Record {
        cursor,
        fence,
        content_root: stored_root,
        payload,
    })
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut encoded = [0_u8; 8];
    encoded.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(encoded)
}

fn corrupt<T>(path: &Path, reason: &str) -> Result<T, Error> {
    Err(Error::Corrupt {
        path: path.to_path_buf(),
        reason: reason.into(),
    })
}

fn record_name(cursor: Cursor) -> String {
    format!("{:020}{RECORD_SUFFIX}", cursor.0)
}

fn fence_name(fence: Fence) -> String {
    format!("{:020}{FENCE_SUFFIX}", fence.0)
}

fn sync_directory(path: &Path) -> Result<(), Error> {
    File::open(path)
        .map_err(Error::Io)?
        .sync_all()
        .map_err(Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;

    static TEST_NONCE: AtomicU64 = AtomicU64::new(1);

    fn test_path(label: &str) -> PathBuf {
        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "fionn-ledger-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    fn open_test(label: &str) -> (PathBuf, DirectoryLedger, Fence) {
        let path = test_path(label);
        let ledger = DirectoryLedger::open(&path).unwrap();
        let fence = ledger.claim_fence(Fence(0)).unwrap();
        (path, ledger, fence)
    }

    /// The background sweep must actually read the bodies, or moving it off the hot path
    /// would have quietly traded the guarantee away rather than relocating it.
    #[test]
    fn background_verification_reports_a_tampered_record() {
        let (path, ledger, fence) = open_test("verify-tamper");
        ledger
            .compare_and_append(Cursor(0), fence, b"first")
            .unwrap();
        ledger
            .compare_and_append(Cursor(1), fence, b"second")
            .unwrap();
        drop(ledger);

        // Clean: the sweep sees both and says so.
        let good = DirectoryLedger::open(&path).unwrap();
        assert_eq!(settled(&good), Verification::Verified { records: 2 });

        // Tampered: a byte of a committed body is changed on disk. `open` still
        // succeeds -- the directory is structurally intact -- and the sweep reports it.
        let record = path.join("records").join(record_name(Cursor(2)));
        let mut bytes = fs::read(&record).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&record, &bytes).unwrap();

        // Both records were stamped as verified, so the reopen does not re-read them...
        let bad = DirectoryLedger::open(&path).unwrap();
        assert_eq!(bad.verification(), Verification::Verified { records: 2 });
        // ...but a READ of that record refuses on the spot, stamp or not...
        assert!(bad.read_after(Cursor(1), 1).is_err());
        // ...and an explicit audit re-checks every body and reports it.
        match bad.verify_all().unwrap() {
            Verification::Failed { .. } => {}
            other => panic!("tampering went unreported: {other:?}"),
        }
        assert!(matches!(bad.verification(), Verification::Failed { .. }));

        fs::remove_dir_all(&path).ok();
    }

    /// KOALA-062 (1): a record is content-verified once, not on every open. Damage to a
    /// stamped record's body is not re-read by a later open (proving it is skipped), while
    /// a record appended since the stamp is still checked.
    #[test]
    fn open_verifies_only_records_appended_since_the_stamp() {
        let (path, ledger, fence) = open_test("stamp");
        ledger.compare_and_append(Cursor(0), fence, b"one").unwrap();
        ledger.compare_and_append(Cursor(1), fence, b"two").unwrap();
        drop(ledger);
        let first = DirectoryLedger::open(&path).unwrap();
        assert_eq!(settled(&first), Verification::Verified { records: 2 });
        assert_eq!(read_stamp(&path, VERIFIED_STAMP), Some(2));

        // Damage record 1 behind the stamp: an open that re-read it would fail.
        let one = path.join("records").join(record_name(Cursor(1)));
        let mut bytes = fs::read(&one).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&one, &bytes).unwrap();
        first
            .compare_and_append(Cursor(2), fence, b"three")
            .unwrap();
        drop(first);

        let second = DirectoryLedger::open(&path).unwrap();
        assert_eq!(settled(&second), Verification::Verified { records: 3 });
        assert_eq!(read_stamp(&path, VERIFIED_STAMP), Some(3));

        // A record appended since the stamp that is bad IS caught by the next open.
        second
            .compare_and_append(Cursor(3), fence, b"four")
            .unwrap();
        let four = path.join("records").join(record_name(Cursor(4)));
        let mut bytes = fs::read(&four).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&four, &bytes).unwrap();
        drop(second);
        let third = DirectoryLedger::open(&path).unwrap();
        assert!(matches!(settled(&third), Verification::Failed { .. }));
        assert_eq!(read_stamp(&path, VERIFIED_STAMP), Some(3));
        fs::remove_dir_all(&path).ok();
    }

    /// A stamp claiming more records than exist is ignored, not trusted.
    /// A cold open reads only fence markers newer than the `fences.verified` stamp:
    /// damage to a stamped marker is not re-read (so it was skipped), while a bad marker
    /// claimed since is still caught.
    #[test]
    fn open_checks_only_fence_markers_since_the_stamp() {
        let (path, ledger, first) = open_test("fence-stamp");
        let second = ledger.claim_fence(first).unwrap();
        drop(ledger);
        let reopened = DirectoryLedger::open(&path).unwrap();
        assert_eq!(read_stamp(&path, FENCES_VERIFIED_STAMP), Some(2));

        let marker = |fence: Fence| path.join("fences").join(fence_name(fence));
        fs::write(marker(first), 7_u64.to_le_bytes()).unwrap();
        let third = reopened.claim_fence(second).unwrap();
        drop(reopened);
        let again = DirectoryLedger::open(&path).unwrap();
        assert_eq!(again.current_fence().unwrap(), third);
        assert_eq!(read_stamp(&path, FENCES_VERIFIED_STAMP), Some(3));

        let fourth = again.claim_fence(third).unwrap();
        drop(again);
        fs::write(marker(fourth), 7_u64.to_le_bytes()).unwrap();
        assert!(matches!(
            DirectoryLedger::open(&path),
            Err(Error::Corrupt { .. })
        ));

        // A stamp beyond the sequence is ignored: every marker is checked again.
        fs::write(marker(fourth), 4_u64.to_le_bytes()).unwrap();
        write_stamp(&path, FENCES_VERIFIED_STAMP, 99).unwrap();
        assert!(matches!(
            DirectoryLedger::open(&path),
            Err(Error::Corrupt { .. })
        ));
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn stamp_beyond_head_is_ignored() {
        let (path, ledger, fence) = open_test("stamp-beyond");
        ledger.compare_and_append(Cursor(0), fence, b"one").unwrap();
        drop(ledger);
        write_stamp(&path, VERIFIED_STAMP, 99).unwrap();
        let one = path.join("records").join(record_name(Cursor(1)));
        let mut bytes = fs::read(&one).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&one, &bytes).unwrap();
        let reopened = DirectoryLedger::open(&path).unwrap();
        assert!(matches!(settled(&reopened), Verification::Failed { .. }));
        fs::remove_dir_all(&path).ok();
    }

    /// KOALA-062 (2): `replay_from` visits every record in order, a window at a time,
    /// across more than one window, starting after the cursor given.
    #[test]
    fn replay_from_streams_in_windows() {
        let (path, ledger, fence) = open_test("replay-from");
        let total = REPLAY_WINDOW as u64 * 2 + 3;
        for i in 0..total {
            ledger
                .compare_and_append(Cursor(i), fence, &i.to_le_bytes())
                .unwrap();
        }
        let mut seen = Vec::new();
        let last = ledger
            .replay_from(Cursor(5), &mut |record| {
                seen.push(record.cursor.0);
                Ok(())
            })
            .unwrap();
        assert_eq!(last, Cursor(total));
        assert_eq!(seen, (6..=total).collect::<Vec<_>>());
        // An empty tail visits nothing and returns the cursor it was given.
        assert_eq!(
            ledger.replay_from(Cursor(total), &mut |_| Ok(())).unwrap(),
            Cursor(total)
        );
        fs::remove_dir_all(&path).ok();
    }

    /// A header whose length field disagrees with the file is rejected before the reader
    /// allocates for it.
    #[test]
    fn oversized_length_field_is_corrupt_not_an_allocation() {
        let (path, ledger, fence) = open_test("length");
        ledger.compare_and_append(Cursor(0), fence, b"x").unwrap();
        let one = path.join("records").join(record_name(Cursor(1)));
        let mut bytes = fs::read(&one).unwrap();
        bytes[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&one, &bytes).unwrap();
        assert!(matches!(
            ledger.read_after(Cursor(0), 1),
            Err(Error::Corrupt { .. })
        ));
        fs::remove_dir_all(&path).ok();
    }

    /// Wait for the background sweep to finish.
    fn settled(ledger: &DirectoryLedger) -> Verification {
        for _ in 0..400 {
            let v = ledger.verification();
            if v != Verification::Pending {
                return v;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("verification never settled")
    }

    #[test]
    fn append_reopens_and_verifies_content() {
        let (path, ledger, fence) = open_test("reopen");
        let receipt = ledger
            .compare_and_append(Cursor(0), fence, b"first")
            .unwrap();
        assert_eq!(receipt.cursor, Cursor(1));
        drop(ledger);

        let recovered = DirectoryLedger::open(&path).unwrap();
        let records = recovered.replay().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payload, b"first");
        // The reopen's background sweep writes its stamp; let it finish before removal.
        settled(&recovered);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn compare_and_append_rejects_stale_cursor() {
        let (path, ledger, fence) = open_test("cursor");
        ledger
            .compare_and_append(Cursor(0), fence, b"first")
            .unwrap();
        assert!(matches!(
            ledger.compare_and_append(Cursor(0), fence, b"second"),
            Err(Error::CursorConflict {
                expected: Cursor(0),
                actual: Cursor(1)
            })
        ));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn later_claim_fences_the_previous_writer() {
        let (path, ledger, first) = open_test("fence");
        let second = ledger.claim_fence(first).unwrap();
        assert!(matches!(
            ledger.compare_and_append(Cursor(0), first, b"stale"),
            Err(Error::StaleFence {
                supplied,
                current
            }) if supplied == first && current == second
        ));
        ledger
            .compare_and_append(Cursor(0), second, b"current")
            .unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn only_one_contender_commits_an_observed_head() {
        let (path, ledger, fence) = open_test("contenders");
        drop(ledger);
        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for payload in [b"left".as_slice(), b"right".as_slice()] {
            let thread_path = path.clone();
            let thread_barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let contender = DirectoryLedger::open(thread_path).unwrap();
                thread_barrier.wait();
                contender.compare_and_append(Cursor(0), fence, payload)
            }));
        }
        barrier.wait();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let reopened = DirectoryLedger::open(&path).unwrap();
        assert_eq!(reopened.head().unwrap(), Cursor(1));
        settled(&reopened);
        fs::remove_dir_all(path).unwrap();
    }

    /// KOALA-055: threads sharing one ledger must exclude each other. With the lock fd
    /// held in the struct, `flock` on that single open file description admitted every
    /// thread at once, so two critical sections overlapped.
    #[test]
    fn threads_sharing_one_ledger_are_mutually_excluded() {
        use std::sync::atomic::AtomicUsize;
        let (path, ledger, _fence) = open_test("exclusion");
        let ledger = Arc::new(ledger);
        let inside = Arc::new(AtomicUsize::new(0));
        let overlaps = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (ledger, inside, overlaps, barrier) = (
                    Arc::clone(&ledger),
                    Arc::clone(&inside),
                    Arc::clone(&overlaps),
                    Arc::clone(&barrier),
                );
                thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..20 {
                        ledger
                            .with_lock(|| {
                                if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                                    overlaps.fetch_add(1, Ordering::SeqCst);
                                }
                                thread::sleep(std::time::Duration::from_micros(200));
                                inside.fetch_sub(1, Ordering::SeqCst);
                                Ok(())
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            overlaps.load(Ordering::SeqCst),
            0,
            "critical sections overlapped"
        );
        fs::remove_dir_all(path).unwrap();
    }

    /// KOALA-055 repro: eight threads racing appends on one shared ledger. Every loser
    /// must see `CursorConflict`, never `Io(AlreadyExists)` from the record hard link,
    /// and every success must be a distinct record.
    #[test]
    fn shared_ledger_losers_see_cursor_conflict() {
        let (path, ledger, fence) = open_test("shared-race");
        let ledger = Arc::new(ledger);
        let barrier = Arc::new(Barrier::new(8));
        // Collected so every thread is spawned before any is joined.
        #[allow(clippy::needless_collect)]
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (ledger, barrier) = (Arc::clone(&ledger), Arc::clone(&barrier));
                thread::spawn(move || {
                    barrier.wait();
                    let mut committed = 0usize;
                    for _ in 0..40 {
                        let head = ledger.head().unwrap();
                        match ledger.compare_and_append(head, fence, b"x") {
                            Ok(_) => committed += 1,
                            Err(Error::CursorConflict { .. }) => {}
                            Err(other) => panic!("loser saw {other:?}, not CursorConflict"),
                        }
                    }
                    committed
                })
            })
            .collect();
        let committed: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(ledger.head().unwrap(), Cursor(committed as u64));
        assert_eq!(ledger.replay().unwrap().len(), committed);
        fs::remove_dir_all(path).unwrap();
    }

    /// A hard link that loses to an unlocked writer is a conflict, not an I/O failure,
    /// and leaves no staging residue behind.
    #[test]
    fn publish_collision_maps_to_cursor_conflict() {
        let (path, ledger, fence) = open_test("collision");
        let (encoded, _) = encode_record(Cursor(1), fence, b"theirs").unwrap();
        let destination = path.join("records").join(record_name(Cursor(1)));
        // Cache head 0, then -- after the cursor check would already have passed --
        // another writer commits cursor 1, and our hard link finds the name taken.
        assert_eq!(ledger.head().unwrap(), Cursor(0));
        let result = ledger.with_lock(|| {
            fs::write(&destination, &encoded).map_err(Error::Io)?;
            ledger.publish_record(Cursor(0), &destination, b"ours")
        });
        assert!(
            matches!(
                result,
                Err(Error::CursorConflict {
                    expected: Cursor(0),
                    actual: Cursor(1)
                })
            ),
            "got {result:?}"
        );
        assert_eq!(fs::read_dir(path.join("staging")).unwrap().count(), 0);
        fs::remove_dir_all(path).unwrap();
    }

    fn batched(every: u32) -> Durability {
        Durability::Batched {
            every: NonZeroU32::new(every).unwrap(),
        }
    }

    /// Group commit: the records directory is synced every `every` appends, by `sync`,
    /// and before a fence claim; under `Full` nothing is ever left pending.
    #[test]
    fn batched_durability_syncs_every_n_on_sync_and_before_claims() {
        let path = test_path("batched");
        let ledger = DirectoryLedger::open_with(&path, batched(3)).unwrap();
        assert_eq!(ledger.durability(), batched(3));
        let fence = ledger.claim_fence(Fence(0)).unwrap();
        let pending = |l: &DirectoryLedger| l.unsynced.load(Ordering::Acquire);
        ledger.compare_and_append(Cursor(0), fence, b"1").unwrap();
        ledger.compare_and_append(Cursor(1), fence, b"2").unwrap();
        assert_eq!(pending(&ledger), 2);
        ledger.compare_and_append(Cursor(2), fence, b"3").unwrap();
        assert_eq!(pending(&ledger), 0, "the third append syncs the batch");
        ledger.compare_and_append(Cursor(3), fence, b"4").unwrap();
        assert_eq!(pending(&ledger), 1);
        ledger.sync().unwrap();
        assert_eq!(pending(&ledger), 0);
        ledger.compare_and_append(Cursor(4), fence, b"5").unwrap();
        let fence = ledger.claim_fence(fence).unwrap();
        assert_eq!(pending(&ledger), 0, "a fence claim syncs pending appends");
        ledger.compare_and_append(Cursor(5), fence, b"6").unwrap();
        drop(ledger);

        // Every append is there and verified after reopening, in either mode.
        let reopened = DirectoryLedger::open(&path).unwrap();
        let payloads: Vec<_> = reopened
            .replay()
            .unwrap()
            .into_iter()
            .map(|r| r.payload)
            .collect();
        assert_eq!(payloads, [b"1", b"2", b"3", b"4", b"5", b"6"]);
        reopened.compare_and_append(Cursor(6), fence, b"7").unwrap();
        assert_eq!(pending(&reopened), 0, "Full leaves nothing pending");
        settled(&reopened);
        fs::remove_dir_all(path).unwrap();
    }

    /// No append leaves a staged copy behind, whatever the durability mode.
    #[test]
    fn appends_leave_no_staging_residue() {
        for durability in [Durability::Full, batched(4)] {
            let path = test_path("no-residue");
            let ledger = DirectoryLedger::open_with(&path, durability).unwrap();
            let fence = ledger.claim_fence(Fence(0)).unwrap();
            for i in 0..5 {
                ledger.compare_and_append(Cursor(i), fence, b"x").unwrap();
            }
            assert_eq!(fs::read_dir(path.join("staging")).unwrap().count(), 0);
            drop(ledger);
            fs::remove_dir_all(path).unwrap();
        }
    }

    #[test]
    fn staging_residue_is_not_replayed() {
        let (path, ledger, _fence) = open_test("residue");
        fs::write(path.join("staging/orphan"), b"partial").unwrap();
        assert_eq!(ledger.replay().unwrap(), Vec::<Record>::new());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn corrupt_committed_payload_is_rejected() {
        let (path, ledger, fence) = open_test("corrupt");
        ledger
            .compare_and_append(Cursor(0), fence, b"sound")
            .unwrap();
        let record_path = path.join("records").join(record_name(Cursor(1)));
        let mut bytes = fs::read(&record_path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(record_path, bytes).unwrap();
        assert!(matches!(ledger.replay(), Err(Error::Corrupt { .. })));
        fs::remove_dir_all(path).unwrap();
    }
}
