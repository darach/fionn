// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Adapter from Apache `object_store` providers to Fionn ledger primitives.

use fionn_ledger::object::{
    CompareAndSwap, ConditionalObjectStore, PutIfAbsent, StoreError, StoredObject,
};
use object_store::path::Path;
use object_store::{
    Error as ObjectError, GetOptions, ObjectStore, PutMode, PutOptions, PutResult, UpdateVersion,
};
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::runtime::{Builder, Runtime};
use url::Url;

/// Provider version used for conditional replacement.
///
/// Both fields are retained because providers differ in whether an `ETag`,
/// generation, version id, or a combination uniquely identifies an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderVersion {
    e_tag: Option<String>,
    version: Option<String>,
}

impl ProviderVersion {
    /// Provider entity tag, when supplied.
    #[must_use]
    pub fn e_tag(&self) -> Option<&str> {
        self.e_tag.as_deref()
    }

    /// Provider generation or version id, when supplied.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    fn from_parts(
        e_tag: Option<String>,
        version: Option<String>,
        operation: &'static str,
    ) -> Result<Self, StoreError> {
        if e_tag.is_none() && version.is_none() {
            return Err(StoreError::new(format!(
                "{operation} returned no conditional object version"
            )));
        }
        Ok(Self { e_tag, version })
    }

    fn as_update(&self) -> UpdateVersion {
        UpdateVersion {
            e_tag: self.e_tag.clone(),
            version: self.version.clone(),
        }
    }
}

/// The process-wide runtime shared by adapters built with [`ObjectStoreAdapter::new`].
///
/// Built once and kept for the life of the process. If building fails, the next call
/// tries again.
fn shared_runtime() -> Result<Arc<Runtime>, StoreError> {
    static SHARED: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);
    let mut slot = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(runtime) = slot.as_ref() {
        return Ok(Arc::clone(runtime));
    }
    let runtime = Arc::new(
        Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("fionn-object-store")
            .enable_all()
            .build()
            .map_err(|_| StoreError::new("could not create object-store runtime"))?,
    );
    // Held across the build on purpose: concurrent first callers must not each build one.
    *slot = Some(Arc::clone(&runtime));
    drop(slot);
    Ok(runtime)
}

/// Synchronous Fionn adapter over an asynchronous provider object store.
///
/// Adapters from [`Self::new`] share one process-wide runtime. Callers that already manage a
/// runtime may provide it with [`Self::with_runtime`]. Synchronous ledger calls
/// must execute outside an asynchronous runtime worker, for example in a
/// serverless handler's blocking section.
#[derive(Clone)]
pub struct ObjectStoreAdapter {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    runtime: Arc<Runtime>,
}

impl Debug for ObjectStoreAdapter {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObjectStoreAdapter")
            .field("store", &self.store.to_string())
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreAdapter {
    /// Adapt a configured provider store under `prefix`.
    ///
    /// # Errors
    ///
    /// Every adapter made this way shares one process-wide runtime (one worker thread),
    /// built on first use and never dropped, so a caller that makes an adapter per
    /// ledger does not get a thread and an event-loop descriptor per ledger (KOALA-062).
    ///
    /// # Errors
    ///
    /// Returns an error when the shared runtime cannot be built.
    pub fn new(store: Arc<dyn ObjectStore>, prefix: Path) -> Result<Self, StoreError> {
        Ok(Self::with_runtime(store, prefix, shared_runtime()?))
    }

    /// Adapt a configured provider store using a caller-owned runtime.
    #[must_use]
    pub const fn with_runtime(
        store: Arc<dyn ObjectStore>,
        prefix: Path,
        runtime: Arc<Runtime>,
    ) -> Self {
        Self {
            store,
            prefix,
            runtime,
        }
    }

    /// Build an adapter from a provider URL and configuration options.
    ///
    /// URL schemes and enabled Cargo features select the provider. Options are
    /// forwarded to the selected provider builder without being logged.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid URL, a provider whose feature is not
    /// enabled, invalid credentials/configuration, or runtime construction.
    pub fn from_url_opts<I, K, V>(url: &str, options: I) -> Result<Self, StoreError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
    {
        let url = Url::parse(url).map_err(|_| StoreError::new("invalid object-store URL"))?;
        let (store, prefix) = object_store::parse_url_opts(&url, options)
            .map_err(|_| StoreError::new("object-store URL or configuration is unsupported"))?;
        let store: Arc<dyn ObjectStore> = store.into();
        Self::new(store, prefix)
    }

    /// Build an adapter from a URL using provider defaults.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::from_url_opts`].
    pub fn from_url(url: &str) -> Result<Self, StoreError> {
        Self::from_url_opts(url, std::iter::empty::<(&str, &str)>())
    }

    fn location(&self, key: &str) -> Result<Path, StoreError> {
        let key = key.trim_matches('/');
        let location = if self.prefix.as_ref().is_empty() {
            key.to_owned()
        } else {
            format!("{}/{key}", self.prefix)
        };
        Path::parse(location).map_err(|_| StoreError::new("invalid Fionn object key"))
    }

    fn current(&self, key: &str) -> Result<Option<StoredObject<ProviderVersion>>, StoreError> {
        let location = self.location(key)?;
        let result = self
            .runtime
            .block_on(self.store.get_opts(&location, GetOptions::default()));
        let result = match result {
            Ok(result) => result,
            Err(ObjectError::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(provider_error("read", &error)),
        };
        let version = ProviderVersion::from_parts(
            result.meta.e_tag.clone(),
            result.meta.version.clone(),
            "read",
        )?;
        let bytes = self
            .runtime
            .block_on(result.bytes())
            .map_err(|error| provider_error("read body", &error))?;
        Ok(Some(StoredObject {
            bytes: bytes.to_vec(),
            version,
        }))
    }

    fn written(result: PutResult, operation: &'static str) -> Result<ProviderVersion, StoreError> {
        ProviderVersion::from_parts(result.e_tag, result.version, operation)
    }

    fn conflict(&self, key: &str) -> Result<CompareAndSwap<ProviderVersion>, StoreError> {
        self.current(key)
            .map(|current| CompareAndSwap::Conflict { current })
    }
}

impl ConditionalObjectStore for ObjectStoreAdapter {
    type Version = ProviderVersion;

    fn get(&self, key: &str) -> Result<Option<StoredObject<Self::Version>>, StoreError> {
        self.current(key)
    }

    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
    ) -> Result<PutIfAbsent<Self::Version>, StoreError> {
        let location = self.location(key)?;
        let result = self.runtime.block_on(self.store.put_opts(
            &location,
            bytes.to_vec().into(),
            PutOptions::from(PutMode::Create),
        ));
        match result {
            Ok(result) => Self::written(result, "create").map(PutIfAbsent::Written),
            Err(error) if is_conflict(&error) => self
                .current(key)?
                .map(PutIfAbsent::Exists)
                .ok_or_else(|| StoreError::new("create conflict had no current object")),
            Err(error) => Err(provider_error("create", &error)),
        }
    }

    fn compare_and_swap(
        &self,
        key: &str,
        expected: Option<&Self::Version>,
        bytes: &[u8],
    ) -> Result<CompareAndSwap<Self::Version>, StoreError> {
        let location = self.location(key)?;
        let mode = expected.map_or(PutMode::Create, |version| {
            PutMode::Update(version.as_update())
        });
        let result = self.runtime.block_on(self.store.put_opts(
            &location,
            bytes.to_vec().into(),
            PutOptions::from(mode),
        ));
        match result {
            Ok(result) => Self::written(result, "compare-and-swap").map(CompareAndSwap::Written),
            Err(error) if is_conflict(&error) || matches!(error, ObjectError::NotFound { .. }) => {
                self.conflict(key)
            }
            Err(error) => Err(provider_error("compare-and-swap", &error)),
        }
    }
}

const fn is_conflict(error: &ObjectError) -> bool {
    matches!(
        error,
        ObjectError::AlreadyExists { .. } | ObjectError::Precondition { .. }
    )
}

fn provider_error(operation: &'static str, error: &ObjectError) -> StoreError {
    let class = match error {
        ObjectError::NotFound { .. } => "not-found",
        ObjectError::InvalidPath { .. } => "invalid-path",
        ObjectError::NotSupported { .. } | ObjectError::NotImplemented { .. } => "unsupported",
        ObjectError::AlreadyExists { .. } | ObjectError::Precondition { .. } => "conflict",
        ObjectError::NotModified { .. } => "not-modified",
        ObjectError::PermissionDenied { .. } => "permission-denied",
        ObjectError::Unauthenticated { .. } => "unauthenticated",
        _ => "provider",
    };
    StoreError::new(format!("{operation} failed ({class})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fionn_ledger::conformance::verify_conditional_store;
    use object_store::memory::InMemory;
    #[cfg(feature = "fs")]
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(feature = "fs")]
    static TEST_NONCE: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn memory_provider_passes_fionn_conformance() {
        let adapter = ObjectStoreAdapter::new(Arc::new(InMemory::new()), Path::ROOT).unwrap();
        let report = verify_conditional_store(&adapter, "apache-memory/conformance").unwrap();
        assert_eq!(report.checks(), 10);
    }

    /// KOALA-062 (3): adapters share one runtime rather than building one each.
    #[test]
    fn adapters_share_one_runtime() {
        let adapters: Vec<_> = (0..64)
            .map(|_| ObjectStoreAdapter::new(Arc::new(InMemory::new()), Path::ROOT).unwrap())
            .collect();
        for adapter in &adapters {
            assert!(Arc::ptr_eq(&adapter.runtime, &adapters[0].runtime));
        }
        // And a shared runtime still serves every adapter.
        for (i, adapter) in adapters.iter().enumerate().take(4) {
            verify_conditional_store(adapter, &format!("shared/{i}")).unwrap();
        }
    }

    #[cfg(feature = "fs")]
    #[test]
    fn filesystem_provider_fails_closed_without_conditional_update() {
        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("fionn-object-store-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let url = Url::from_directory_path(&root).unwrap().to_string();

        let adapter = ObjectStoreAdapter::from_url(&url).unwrap();
        let failure = verify_conditional_store(&adapter, "filesystem/conformance").unwrap_err();
        assert_eq!(failure.check(), "versioned-compare-and-swap");
        std::fs::remove_dir_all(root).unwrap();
    }
}
