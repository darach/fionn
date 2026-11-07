//! Reusable conformance checks for conditional object-store adapters.

use crate::object::{
    CompareAndSwap, ConditionalObjectStore, PutIfAbsent, StoreError, StoredObject,
};
use std::fmt::{Display, Formatter};
use std::sync::{Arc, Barrier};
use std::thread;

/// Successful conformance evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConformanceReport {
    checks: usize,
}

impl ConformanceReport {
    /// Number of semantic assertions exercised.
    #[must_use]
    pub const fn checks(self) -> usize {
        self.checks
    }
}

/// A provider violated the conditional object-store contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceFailure {
    check: &'static str,
    detail: String,
}

impl ConformanceFailure {
    /// Stable check name suitable for generated provider evidence.
    #[must_use]
    pub const fn check(&self) -> &'static str {
        self.check
    }

    /// Provider-safe diagnostic without credentials or object content.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl Display for ConformanceFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "conditional-store check {} failed: {}",
            self.check, self.detail
        )
    }
}

impl std::error::Error for ConformanceFailure {}

/// Verify the semantics Fionn requires from a provider adapter.
///
/// `prefix` must name a fresh, isolated namespace. The checks intentionally
/// leave their small objects behind so the caller can audit them and apply its
/// provider-specific erasure procedure after collecting evidence.
///
/// # Errors
///
/// Returns the first adapter error or semantic contract violation.
#[allow(clippy::too_many_lines)]
pub fn verify_conditional_store<S>(
    store: &S,
    prefix: &str,
) -> Result<ConformanceReport, ConformanceFailure>
where
    S: ConditionalObjectStore + Clone + 'static,
{
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        return failure("isolated-prefix", "prefix must not be empty");
    }

    let missing = format!("{prefix}/missing");
    if get(store, &missing, "missing-read")?.is_some() {
        return failure("missing-read", "fresh key was present");
    }

    let immutable = format!("{prefix}/immutable");
    let immutable_version = match put(store, &immutable, b"alpha", "immutable-create")? {
        PutIfAbsent::Written(version) => version,
        PutIfAbsent::Exists(_) => {
            return failure("immutable-create", "fresh key already existed");
        }
    };
    let observed = required(
        get(store, &immutable, "read-after-create")?,
        "read-after-create",
    )?;
    if observed.bytes != b"alpha" || observed.version != immutable_version {
        return failure(
            "read-after-create",
            "bytes or returned version were not immediately observable",
        );
    }
    match put(store, &immutable, b"replacement", "immutable-preservation")? {
        PutIfAbsent::Exists(current)
            if current.bytes == b"alpha" && current.version == immutable_version => {}
        PutIfAbsent::Exists(_) => {
            return failure(
                "immutable-preservation",
                "create conflict returned the wrong current object",
            );
        }
        PutIfAbsent::Written(_) => {
            return failure(
                "immutable-preservation",
                "create replaced an existing object",
            );
        }
    }

    let conditional = format!("{prefix}/conditional");
    let first_version = match swap(store, &conditional, None, b"one", "absent-compare-and-swap")? {
        CompareAndSwap::Written(version) => version,
        CompareAndSwap::Conflict { .. } => {
            return failure("absent-compare-and-swap", "fresh key reported a conflict");
        }
    };
    let second_version = match swap(
        store,
        &conditional,
        Some(&first_version),
        b"two",
        "versioned-compare-and-swap",
    )? {
        CompareAndSwap::Written(version) => version,
        CompareAndSwap::Conflict { .. } => {
            return failure("versioned-compare-and-swap", "current version was rejected");
        }
    };
    if first_version == second_version {
        return failure(
            "version-advance",
            "replacement did not change the opaque version",
        );
    }
    match swap(
        store,
        &conditional,
        Some(&first_version),
        b"stale",
        "stale-version-conflict",
    )? {
        CompareAndSwap::Conflict {
            current: Some(current),
        } if current.bytes == b"two" && current.version == second_version => {}
        CompareAndSwap::Conflict { .. } => {
            return failure(
                "stale-version-conflict",
                "conflict did not return the current object",
            );
        }
        CompareAndSwap::Written(_) => {
            return failure(
                "stale-version-conflict",
                "stale version replaced current data",
            );
        }
    }
    match swap(
        store,
        &conditional,
        None,
        b"must-not-replace",
        "absent-precondition-conflict",
    )? {
        CompareAndSwap::Conflict {
            current: Some(current),
        } if current.bytes == b"two" && current.version == second_version => {}
        CompareAndSwap::Conflict { .. } => {
            return failure(
                "absent-precondition-conflict",
                "conflict did not return the current object",
            );
        }
        CompareAndSwap::Written(_) => {
            return failure(
                "absent-precondition-conflict",
                "absence precondition replaced current data",
            );
        }
    }

    verify_contenders(store, prefix)?;
    Ok(ConformanceReport { checks: 10 })
}

fn verify_contenders<S>(store: &S, prefix: &str) -> Result<(), ConformanceFailure>
where
    S: ConditionalObjectStore + Clone + 'static,
{
    let key = format!("{prefix}/contenders");
    let version = match put(store, &key, b"base", "contender-setup")? {
        PutIfAbsent::Written(version) => version,
        PutIfAbsent::Exists(_) => return failure("contender-setup", "fresh key already existed"),
    };
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for payload in [b"left".to_vec(), b"right".to_vec()] {
        let contender = S::clone(store);
        let contender_key = key.clone();
        let contender_version = version.clone();
        let contender_barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            contender_barrier.wait();
            let result =
                contender.compare_and_swap(&contender_key, Some(&contender_version), &payload);
            (payload, result)
        }));
    }
    barrier.wait();
    let results = handles
        .into_iter()
        .map(|handle| {
            handle.join().map_err(|_| ConformanceFailure {
                check: "single-contender-wins",
                detail: "contender thread panicked".into(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut winner = None;
    let mut conflicts = 0;
    for (payload, result) in results {
        match result.map_err(|error| adapter("single-contender-wins", &error))? {
            CompareAndSwap::Written(_) => {
                if winner.replace(payload).is_some() {
                    return failure("single-contender-wins", "more than one CAS succeeded");
                }
            }
            CompareAndSwap::Conflict { current: Some(_) } => conflicts += 1,
            CompareAndSwap::Conflict { current: None } => {
                return failure("single-contender-wins", "conflict lost the current object");
            }
        }
    }
    let winner = required(winner, "single-contender-wins")?;
    if conflicts != 1 {
        return failure(
            "single-contender-wins",
            "exactly one contender must conflict",
        );
    }
    let current = required(get(store, &key, "winner-visible")?, "winner-visible")?;
    if current.bytes != winner {
        return failure(
            "winner-visible",
            "final bytes do not belong to the CAS winner",
        );
    }
    Ok(())
}

fn get<S: ConditionalObjectStore>(
    store: &S,
    key: &str,
    check: &'static str,
) -> Result<Option<StoredObject<S::Version>>, ConformanceFailure> {
    store.get(key).map_err(|error| adapter(check, &error))
}

fn put<S: ConditionalObjectStore>(
    store: &S,
    key: &str,
    bytes: &[u8],
    check: &'static str,
) -> Result<PutIfAbsent<S::Version>, ConformanceFailure> {
    store
        .put_if_absent(key, bytes)
        .map_err(|error| adapter(check, &error))
}

fn swap<S: ConditionalObjectStore>(
    store: &S,
    key: &str,
    expected: Option<&S::Version>,
    bytes: &[u8],
    check: &'static str,
) -> Result<CompareAndSwap<S::Version>, ConformanceFailure> {
    store
        .compare_and_swap(key, expected, bytes)
        .map_err(|error| adapter(check, &error))
}

fn required<T>(value: Option<T>, check: &'static str) -> Result<T, ConformanceFailure> {
    value.ok_or_else(|| ConformanceFailure {
        check,
        detail: "required value was absent".into(),
    })
}

fn adapter(check: &'static str, error: &StoreError) -> ConformanceFailure {
    ConformanceFailure {
        check,
        detail: error.to_string(),
    }
}

fn failure<T>(check: &'static str, detail: &str) -> Result<T, ConformanceFailure> {
    Err(ConformanceFailure {
        check,
        detail: detail.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::MemoryObjectStore;

    #[test]
    fn memory_adapter_satisfies_provider_contract() {
        let report =
            verify_conditional_store(&MemoryObjectStore::default(), "memory/conformance").unwrap();
        assert_eq!(report.checks(), 10);
    }
}
