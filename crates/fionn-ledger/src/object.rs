//! Content-addressed ledger over conditional object storage.
//!
//! [`ConditionalObjectStore`] is deliberately smaller than a general cloud
//! storage API. Fionn owns record framing, the hash-linked replay chain, cursor
//! assignment, fencing, and conflict interpretation.

use crate::{AppendReceipt, Cursor, Error, Fence, LedgerStore, Record};
use fionn_cas::{Sha256Scheme, content_root};
use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Formatter};
use std::sync::{Arc, Mutex, MutexGuard};

const HEAD_MAGIC: &[u8; 8] = b"FIONNLH1";
const NODE_MAGIC: &[u8; 8] = b"FIONNLN1";
const HEAD_LEN: usize = 56;
const NODE_HEADER_LEN: usize = 96;
const MAX_CLAIM_RETRIES: usize = 8;
const ZERO_ROOT: [u8; 32] = [0; 32];

/// An adapter failure that is not a conditional-write conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    message: String,
}

impl StoreError {
    /// Create an adapter failure with provider-safe context.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl Display for StoreError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

/// Bytes and the opaque provider version observed with them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject<V> {
    /// Object content.
    pub bytes: Vec<u8>,
    /// Version used by a subsequent conditional update.
    pub version: V,
}

/// Outcome of immutable create-if-absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutIfAbsent<V> {
    /// This call created the object.
    Written(V),
    /// The key already contained an object.
    Exists(StoredObject<V>),
}

/// Outcome of a versioned compare-and-swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareAndSwap<V> {
    /// This call durably installed the new bytes.
    Written(V),
    /// The expected version did not match.
    Conflict {
        /// Current linearizable object, or None when absent.
        current: Option<StoredObject<V>>,
    },
}

/// Minimal provider primitive required by [`ObjectLedger`].
///
/// Implementations must make reads and compare-and-swap linearizable.
/// Put-if-absent must never replace existing bytes. Successful writes must be
/// durable before reporting success, and replacement must change the version.
pub trait ConditionalObjectStore: Send + Sync {
    /// Opaque object version used for conditional replacement.
    type Version: Clone + Debug + Eq + Send + Sync;

    /// Read one object and its current version.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when no linearizable result can be established.
    fn get(&self, key: &str) -> Result<Option<StoredObject<Self::Version>>, StoreError>;

    /// Create an immutable object without replacing existing bytes.
    ///
    /// # Errors
    ///
    /// Returns an adapter error for provider failures.
    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
    ) -> Result<PutIfAbsent<Self::Version>, StoreError>;

    /// Replace a key only when its version equals expected.
    ///
    /// None means that the key must be absent. Conflicts return the current
    /// linearizable object so Fionn can classify cursor and fence races.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when the outcome cannot be established.
    fn compare_and_swap(
        &self,
        key: &str,
        expected: Option<&Self::Version>,
        bytes: &[u8],
    ) -> Result<CompareAndSwap<Self::Version>, StoreError>;
}

/// Fionn ledger with one mutable head and immutable hash-linked records.
#[derive(Debug)]
pub struct ObjectLedger<S> {
    store: S,
    namespace: String,
}

impl<S: ConditionalObjectStore> ObjectLedger<S> {
    /// Open a namespaced ledger and validate its head.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty namespace, adapter failure, or corrupt
    /// existing head.
    pub fn open(store: S, namespace: impl Into<String>) -> Result<Self, Error> {
        let namespace = namespace.into();
        let namespace = namespace.trim_matches('/').to_owned();
        if namespace.is_empty() {
            return Err(Error::ObjectStore(StoreError::new(
                "ledger namespace must not be empty",
            )));
        }
        let ledger = Self { store, namespace };
        ledger.read_head()?;
        Ok(ledger)
    }

    /// Borrow the provider adapter for conformance and fault tests.
    #[must_use]
    pub const fn store(&self) -> &S {
        &self.store
    }

    /// Consume the ledger and return its provider adapter.
    pub fn into_store(self) -> S {
        self.store
    }

    fn head_key(&self) -> String {
        format!("{}/head", self.namespace)
    }

    fn record_key(&self, root: &[u8; 32]) -> String {
        format!("{}/records/{}", self.namespace, encode_hex(root))
    }

    fn read_head(&self) -> Result<HeadSnapshot<S::Version>, Error> {
        let key = self.head_key();
        match self.store.get(&key).map_err(Error::ObjectStore)? {
            Some(object) => Ok(HeadSnapshot {
                head: decode_head(&key, &object.bytes)?,
                version: Some(object.version),
            }),
            None => Ok(HeadSnapshot {
                head: Head::default(),
                version: None,
            }),
        }
    }

    fn conflict_head(&self, current: Option<StoredObject<S::Version>>) -> Result<Head, Error> {
        match current {
            Some(object) => decode_head(&self.head_key(), &object.bytes),
            None => Ok(Head::default()),
        }
    }

    fn load_node(&self, root: [u8; 32], cursor: Cursor) -> Result<Node, Error> {
        let key = self.record_key(&root);
        let object = self
            .store
            .get(&key)
            .map_err(Error::ObjectStore)?
            .ok_or_else(|| Error::ObjectCorrupt {
                key: key.clone(),
                reason: "committed head references a missing record".into(),
            })?;
        if hash_bytes(&object.bytes)? != root {
            return object_corrupt(&key, "record bytes do not match their content key");
        }
        decode_node(&key, &object.bytes, cursor)
    }

    fn committed_receipt(
        &self,
        mut head: Head,
        cursor: Cursor,
        fence: Fence,
        payload: &[u8],
    ) -> Result<Option<AppendReceipt>, Error> {
        while head.cursor >= cursor && head.cursor != Cursor(0) {
            let node = self.load_node(head.tip, head.cursor)?;
            if node.cursor == cursor {
                return if node.fence == fence && node.payload == payload {
                    Ok(Some(AppendReceipt {
                        cursor,
                        fence,
                        content_root: node.payload_root,
                    }))
                } else {
                    Ok(None)
                };
            }
            head.cursor = Cursor(head.cursor.0 - 1);
            head.tip = node.previous;
        }
        Ok(None)
    }
}

impl<S: ConditionalObjectStore> LedgerStore for ObjectLedger<S> {
    fn head(&self) -> Result<Cursor, Error> {
        self.read_head().map(|snapshot| snapshot.head.cursor)
    }

    fn current_fence(&self) -> Result<Fence, Error> {
        self.read_head().map(|snapshot| snapshot.head.fence)
    }

    fn claim_fence(&self, expected: Fence) -> Result<Fence, Error> {
        for _ in 0..MAX_CLAIM_RETRIES {
            let snapshot = self.read_head()?;
            if snapshot.head.fence != expected {
                return Err(Error::FenceConflict {
                    expected,
                    actual: snapshot.head.fence,
                });
            }
            let claimed = Fence(expected.0.checked_add(1).ok_or(Error::FenceOverflow)?);
            let replacement = Head {
                fence: claimed,
                ..snapshot.head
            };
            let result = self.store.compare_and_swap(
                &self.head_key(),
                snapshot.version.as_ref(),
                &encode_head(replacement),
            );
            match result {
                Ok(CompareAndSwap::Written(_)) => return Ok(claimed),
                Ok(CompareAndSwap::Conflict { current }) => {
                    let actual = self.conflict_head(current)?;
                    if actual.fence != expected {
                        return Err(Error::FenceConflict {
                            expected,
                            actual: actual.fence,
                        });
                    }
                }
                Err(source) => {
                    // A numeric fence cannot identify which contender won an
                    // ambiguous CAS. Never grant ownership from observation:
                    // a fresh opener can safely supersede it with a new claim.
                    return Err(Error::IndeterminateObjectStore {
                        operation: "fence claim",
                        source,
                    });
                }
            }
        }
        Err(Error::Contention)
    }

    fn compare_and_append(
        &self,
        expected: Cursor,
        fence: Fence,
        payload: &[u8],
    ) -> Result<AppendReceipt, Error> {
        let snapshot = self.read_head()?;
        let cursor = Cursor(expected.0.checked_add(1).ok_or(Error::CursorOverflow)?);
        if (snapshot.head.cursor != expected || snapshot.head.fence != fence)
            && let Some(receipt) = self.committed_receipt(snapshot.head, cursor, fence, payload)?
        {
            return Ok(receipt);
        }
        if snapshot.head.fence != fence {
            return Err(Error::StaleFence {
                supplied: fence,
                current: snapshot.head.fence,
            });
        }
        if snapshot.head.cursor != expected {
            return Err(Error::CursorConflict {
                expected,
                actual: snapshot.head.cursor,
            });
        }
        let (node, payload_root) = encode_node(cursor, fence, snapshot.head.tip, payload)?;
        let node_root = hash_bytes(&node)?;
        let node_key = self.record_key(&node_root);
        if let PutIfAbsent::Exists(existing) = self
            .store
            .put_if_absent(&node_key, &node)
            .map_err(Error::ObjectStore)?
            && existing.bytes != node
        {
            return object_corrupt(&node_key, "content-addressed key contains different bytes");
        }
        let replacement = Head {
            cursor,
            fence,
            tip: node_root,
        };
        let result = self.store.compare_and_swap(
            &self.head_key(),
            snapshot.version.as_ref(),
            &encode_head(replacement),
        );
        match result {
            Ok(CompareAndSwap::Written(_)) => Ok(AppendReceipt {
                cursor,
                fence,
                content_root: payload_root,
            }),
            Ok(CompareAndSwap::Conflict { current }) => {
                let actual = self.conflict_head(current)?;
                if let Some(receipt) = self.committed_receipt(actual, cursor, fence, payload)? {
                    return Ok(receipt);
                }
                if actual.fence == fence {
                    Err(Error::CursorConflict {
                        expected,
                        actual: actual.cursor,
                    })
                } else {
                    Err(Error::StaleFence {
                        supplied: fence,
                        current: actual.fence,
                    })
                }
            }
            Err(source) => match self.read_head() {
                Ok(actual) => self
                    .committed_receipt(actual.head, cursor, fence, payload)?
                    .ok_or(Error::ObjectStore(source)),
                Err(Error::ObjectStore(_)) => Err(Error::IndeterminateObjectStore {
                    operation: "append",
                    source,
                }),
                Err(error) => Err(error),
            },
        }
    }

    fn replay(&self) -> Result<Vec<Record>, Error> {
        let mut head = self.read_head()?.head;
        // Do not trust a remote cursor as an allocation size before validating
        // the chain it names.
        let mut records = Vec::new();
        while head.cursor != Cursor(0) {
            let node = self.load_node(head.tip, head.cursor)?;
            records.push(Record {
                cursor: node.cursor,
                fence: node.fence,
                content_root: node.payload_root,
                payload: node.payload,
            });
            head.cursor = Cursor(head.cursor.0 - 1);
            head.tip = node.previous;
        }
        if head.tip != ZERO_ROOT {
            return object_corrupt(&self.head_key(), "empty prefix has a non-empty tip");
        }
        records.reverse();
        Ok(records)
    }

    /// The chain links backwards from the head, so a window cannot be read without
    /// walking everything after it; the default windowed visit would re-walk the chain
    /// once per window. Walk it once instead.
    fn replay_from(
        &self,
        after: Cursor,
        visit: &mut dyn FnMut(Record) -> Result<(), Error>,
    ) -> Result<Cursor, Error> {
        let mut last = after;
        for record in self.replay()? {
            if record.cursor > after {
                last = record.cursor;
                visit(record)?;
            }
        }
        Ok(last)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Head {
    cursor: Cursor,
    fence: Fence,
    tip: [u8; 32],
}

#[derive(Debug)]
struct HeadSnapshot<V> {
    head: Head,
    version: Option<V>,
}

#[derive(Debug)]
struct Node {
    cursor: Cursor,
    fence: Fence,
    previous: [u8; 32],
    payload_root: [u8; 32],
    payload: Vec<u8>,
}

fn encode_head(head: Head) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEAD_LEN);
    bytes.extend_from_slice(HEAD_MAGIC);
    bytes.extend_from_slice(&head.fence.0.to_le_bytes());
    bytes.extend_from_slice(&head.cursor.0.to_le_bytes());
    bytes.extend_from_slice(&head.tip);
    bytes
}

fn decode_head(key: &str, bytes: &[u8]) -> Result<Head, Error> {
    if bytes.len() != HEAD_LEN || &bytes[..HEAD_MAGIC.len()] != HEAD_MAGIC {
        return object_corrupt(key, "invalid head framing");
    }
    let fence = Fence(read_number(bytes, 8));
    let cursor = Cursor(read_number(bytes, 16));
    let mut tip = [0_u8; 32];
    tip.copy_from_slice(&bytes[24..HEAD_LEN]);
    if (cursor == Cursor(0)) != (tip == ZERO_ROOT) {
        return object_corrupt(key, "cursor and tip emptiness disagree");
    }
    Ok(Head { cursor, fence, tip })
}

fn encode_node(
    cursor: Cursor,
    fence: Fence,
    previous: [u8; 32],
    payload: &[u8],
) -> Result<(Vec<u8>, [u8; 32]), Error> {
    let payload_root = hash_bytes(payload)?;
    let length = u64::try_from(payload.len()).map_err(|_| Error::CursorOverflow)?;
    let mut bytes = Vec::with_capacity(NODE_HEADER_LEN + payload.len());
    bytes.extend_from_slice(NODE_MAGIC);
    bytes.extend_from_slice(&cursor.0.to_le_bytes());
    bytes.extend_from_slice(&fence.0.to_le_bytes());
    bytes.extend_from_slice(&previous);
    bytes.extend_from_slice(&payload_root);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(payload);
    Ok((bytes, payload_root))
}

fn decode_node(key: &str, bytes: &[u8], expected: Cursor) -> Result<Node, Error> {
    if bytes.len() < NODE_HEADER_LEN || &bytes[..NODE_MAGIC.len()] != NODE_MAGIC {
        return object_corrupt(key, "invalid or truncated record framing");
    }
    let cursor = Cursor(read_number(bytes, 8));
    let fence = Fence(read_number(bytes, 16));
    if cursor != expected {
        return object_corrupt(key, "record cursor does not match replay position");
    }
    let mut previous = [0_u8; 32];
    previous.copy_from_slice(&bytes[24..56]);
    let mut payload_root = [0_u8; 32];
    payload_root.copy_from_slice(&bytes[56..88]);
    let payload_length =
        usize::try_from(read_number(bytes, 88)).map_err(|_| Error::ObjectCorrupt {
            key: key.into(),
            reason: "payload length is not representable".into(),
        })?;
    if bytes.len() != NODE_HEADER_LEN + payload_length {
        return object_corrupt(key, "payload length does not match record framing");
    }
    let payload = bytes[NODE_HEADER_LEN..].to_vec();
    if hash_bytes(&payload)? != payload_root {
        return object_corrupt(key, "payload content root does not match");
    }
    Ok(Node {
        cursor,
        fence,
        previous,
        payload_root,
        payload,
    })
}

fn hash_bytes(bytes: &[u8]) -> Result<[u8; 32], Error> {
    content_root(&Sha256Scheme, [bytes]).ok_or_else(|| Error::ObjectCorrupt {
        key: String::new(),
        reason: "one-leaf content root was absent".into(),
    })
}

fn read_number(bytes: &[u8], offset: usize) -> u64 {
    let mut encoded = [0_u8; 8];
    encoded.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(encoded)
}

fn object_corrupt<T>(key: &str, reason: &str) -> Result<T, Error> {
    Err(Error::ObjectCorrupt {
        key: key.into(),
        reason: reason.into(),
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

/// Deterministic, cloneable fake for adapter and lifecycle tests.
#[derive(Debug, Clone, Default)]
pub struct MemoryObjectStore {
    inner: Arc<Mutex<MemoryState>>,
}

/// One-shot compare-and-swap failure injected by [`MemoryObjectStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasFault {
    /// Fail without changing the object.
    BeforeWrite,
    /// Change the object, then lose the successful response.
    AfterWrite,
}

#[derive(Debug, Default)]
struct MemoryState {
    objects: BTreeMap<String, StoredObject<u64>>,
    next_version: u64,
    next_cas_fault: Option<CasFault>,
}

impl MemoryObjectStore {
    /// Number of materialized objects, including unreachable records.
    ///
    /// # Errors
    ///
    /// Returns an error if another thread poisoned the fake store.
    pub fn object_count(&self) -> Result<usize, StoreError> {
        self.lock().map(|state| state.objects.len())
    }

    /// Inject one deterministic conditional-write failure.
    ///
    /// # Errors
    ///
    /// Returns an error if another thread poisoned the fake store.
    pub fn inject_next_cas_fault(&self, fault: CasFault) -> Result<(), StoreError> {
        self.lock()
            .map(|mut state| state.next_cas_fault = Some(fault))
    }

    fn lock(&self) -> Result<MutexGuard<'_, MemoryState>, StoreError> {
        self.inner
            .lock()
            .map_err(|_| StoreError::new("memory object store lock poisoned"))
    }
}

impl ConditionalObjectStore for MemoryObjectStore {
    type Version = u64;

    fn get(&self, key: &str) -> Result<Option<StoredObject<Self::Version>>, StoreError> {
        self.lock().map(|state| state.objects.get(key).cloned())
    }

    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
    ) -> Result<PutIfAbsent<Self::Version>, StoreError> {
        let mut state = self.lock()?;
        if let Some(object) = state.objects.get(key) {
            return Ok(PutIfAbsent::Exists(object.clone()));
        }
        state.next_version = state
            .next_version
            .checked_add(1)
            .ok_or_else(|| StoreError::new("memory object version overflow"))?;
        let version = state.next_version;
        state.objects.insert(
            key.into(),
            StoredObject {
                bytes: bytes.to_vec(),
                version,
            },
        );
        drop(state);
        Ok(PutIfAbsent::Written(version))
    }

    fn compare_and_swap(
        &self,
        key: &str,
        expected: Option<&Self::Version>,
        bytes: &[u8],
    ) -> Result<CompareAndSwap<Self::Version>, StoreError> {
        let mut state = self.lock()?;
        let fault = state.next_cas_fault.take();
        if fault == Some(CasFault::BeforeWrite) {
            return Err(StoreError::new("injected failure before compare-and-swap"));
        }
        let matches = match (expected, state.objects.get(key)) {
            (None, None) => true,
            (Some(expected), Some(current)) => *expected == current.version,
            _ => false,
        };
        if !matches {
            return Ok(CompareAndSwap::Conflict {
                current: state.objects.get(key).cloned(),
            });
        }
        state.next_version = state
            .next_version
            .checked_add(1)
            .ok_or_else(|| StoreError::new("memory object version overflow"))?;
        let version = state.next_version;
        state.objects.insert(
            key.into(),
            StoredObject {
                bytes: bytes.to_vec(),
                version,
            },
        );
        if fault == Some(CasFault::AfterWrite) {
            return Err(StoreError::new(
                "injected lost response after compare-and-swap",
            ));
        }
        drop(state);
        Ok(CompareAndSwap::Written(version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;

    fn ledger(store: &MemoryObjectStore, namespace: &str) -> ObjectLedger<MemoryObjectStore> {
        ObjectLedger::open(store.clone(), namespace).unwrap()
    }

    #[test]
    fn empty_ledger_has_zero_cursor_and_fence() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "empty");
        assert_eq!(ledger.head().unwrap(), Cursor(0));
        assert_eq!(ledger.current_fence().unwrap(), Fence(0));
        assert_eq!(ledger.replay().unwrap(), Vec::<Record>::new());
    }

    #[test]
    fn append_reopens_and_replays_hash_chain() {
        let store = MemoryObjectStore::default();
        let first = ledger(&store, "replay");
        let fence = first.claim_fence(Fence(0)).unwrap();
        first.compare_and_append(Cursor(0), fence, b"one").unwrap();
        first.compare_and_append(Cursor(1), fence, b"two").unwrap();
        let reopened = ledger(&store, "replay");
        let payloads: Vec<_> = reopened
            .replay()
            .unwrap()
            .into_iter()
            .map(|record| record.payload)
            .collect();
        assert_eq!(payloads, [b"one".to_vec(), b"two".to_vec()]);
    }

    #[test]
    fn later_claim_fences_previous_writer() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "fence");
        let first = ledger.claim_fence(Fence(0)).unwrap();
        let second = ledger.claim_fence(first).unwrap();
        assert!(matches!(
            ledger.compare_and_append(Cursor(0), first, b"stale"),
            Err(Error::StaleFence {
                supplied,
                current
            }) if supplied == first && current == second
        ));
    }

    #[test]
    fn one_conditional_head_update_wins() {
        let store = MemoryObjectStore::default();
        let owner = ledger(&store, "contenders");
        let fence = owner.claim_fence(Fence(0)).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for payload in [b"left".as_slice(), b"right".as_slice()] {
            let contender = ledger(&store, "contenders");
            let thread_barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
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
        assert_eq!(owner.head().unwrap(), Cursor(1));
        assert_eq!(owner.replay().unwrap().len(), 1);
    }

    #[test]
    fn unreachable_objects_are_not_authority() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "residue");
        assert!(matches!(
            store
                .put_if_absent("residue/records/unreferenced", b"crash residue")
                .unwrap(),
            PutIfAbsent::Written(_)
        ));
        assert_eq!(store.object_count().unwrap(), 1);
        assert_eq!(ledger.replay().unwrap(), Vec::<Record>::new());
    }

    #[test]
    fn lost_append_response_is_recovered_from_reachable_chain() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "lost-append-response");
        let fence = ledger.claim_fence(Fence(0)).unwrap();
        store.inject_next_cas_fault(CasFault::AfterWrite).unwrap();
        let receipt = ledger
            .compare_and_append(Cursor(0), fence, b"committed")
            .unwrap();
        assert_eq!(receipt.cursor, Cursor(1));
        assert_eq!(ledger.replay().unwrap()[0].payload, b"committed");
    }

    #[test]
    fn ambiguous_fence_claim_never_grants_shared_ownership() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "lost-fence-response");
        store.inject_next_cas_fault(CasFault::AfterWrite).unwrap();
        assert!(matches!(
            ledger.claim_fence(Fence(0)),
            Err(Error::IndeterminateObjectStore {
                operation: "fence claim",
                ..
            })
        ));
        assert_eq!(ledger.current_fence().unwrap(), Fence(1));
        assert_eq!(ledger.claim_fence(Fence(1)).unwrap(), Fence(2));
    }

    #[test]
    fn failed_append_before_cas_is_not_replayed() {
        let store = MemoryObjectStore::default();
        let ledger = ledger(&store, "pre-append-failure");
        let fence = ledger.claim_fence(Fence(0)).unwrap();
        store.inject_next_cas_fault(CasFault::BeforeWrite).unwrap();
        assert!(matches!(
            ledger.compare_and_append(Cursor(0), fence, b"not committed"),
            Err(Error::ObjectStore(_))
        ));
        assert_eq!(ledger.replay().unwrap(), Vec::<Record>::new());
    }
}
