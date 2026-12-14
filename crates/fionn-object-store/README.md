# fionn-object-store

This crate adapts Apache `object_store` implementations to Fionn's narrower
conditional object contract. Fionn still owns record framing, content roots,
cursors, writer fencing, lost-response recovery, and replay authority.

The base adapter works with the deterministic memory store. Cargo features
compile AWS S3 and S3-compatible services, Azure Blob Storage, Google Cloud
Storage, local filesystem, or HTTP/WebDAV transports. Compilation is not
promotion: every configured endpoint must pass Fionn's reusable
conditional-store conformance suite. The third-party local filesystem store is
retained as a negative test because it lacks versioned conditional update;
Fionn's own `DirectoryLedger` remains the conformant local durable backend.
