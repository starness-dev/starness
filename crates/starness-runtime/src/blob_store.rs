//! Durable, instance-scoped blob storage backed by `object_store` (raw bytes)
//! and [`InstanceStore`] (indexed metadata).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use bytes::Bytes;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _, PutPayload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use starness_ir::detect_mime;
use uuid::Uuid;

use crate::store::InstanceStore;

/// Durable reference to an uploaded or stored binary/text blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub blob_id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Indexed metadata record stored in [`InstanceStore`] for each object in [`ObjectStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredBlobMeta {
    pub machine_id: String,
    pub instance_id: String,
    pub object_key: String,
    pub created_at_ms: u64,
    pub blob_ref: BlobRef,
}

/// Computes the default local blob directory placed beside a file-backed SQLite database
/// (`<db_parent>/<db_stem>.blobs`).
pub fn default_blob_root_for_db(db_target: &str) -> PathBuf {
    let db_path = Path::new(db_target);
    let stem = db_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("starness");
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}.blobs"))
}

/// Sanitizes an untrusted upload filename by stripping path components, control chars,
/// and outer dots.
pub fn sanitize_upload_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '\0')
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        return "upload.bin".to_owned();
    }
    const MAX_LEN: usize = 180;
    if trimmed.chars().count() <= MAX_LEN {
        return trimmed.to_owned();
    }
    if let Some((stem, ext)) = trimmed.rsplit_once('.')
        && !ext.is_empty()
        && ext.chars().count() <= 16
        && !stem.is_empty()
    {
        let keep_stem = MAX_LEN.saturating_sub(ext.chars().count() + 1).max(1);
        let prefix: String = stem.chars().take(keep_stem).collect();
        return format!("{prefix}.{ext}");
    }
    trimmed.chars().take(MAX_LEN).collect()
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn new_blob_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Encodes an untrusted scope identifier into a single collision-resistant object path segment.
fn scoped_segment(raw: &str, fallback: &str) -> String {
    let is_safe = !raw.is_empty()
        && raw != "."
        && raw != ".."
        && raw.len() <= 128
        && !raw.starts_with("e_")
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if is_safe {
        return raw.to_owned();
    }
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix = if sanitized.is_empty() {
        fallback.to_owned()
    } else {
        sanitized.chars().take(64).collect()
    };
    let hash = sha256_hex(raw.as_bytes());
    format!("e_{prefix}_{}", &hash[..16])
}

fn build_object_key(machine_id: &str, instance_id: &str, blob_id: &str) -> ObjectPath {
    ObjectPath::from_iter([
        scoped_segment(machine_id, "machine"),
        scoped_segment(instance_id, "instance"),
        blob_id.to_owned(),
    ])
}

/// Option A blob store pairing any [`object_store::ObjectStore`] (for raw bytes) with an
/// [`InstanceStore`] (for indexed metadata, scoping, and cascading lifecycle cleanup).
///
/// Every operation is strictly scoped by `(machine_id, instance_id)` so two machines
/// sharing an `instance_id` never collide or purge each other's blobs.
#[derive(Clone)]
pub struct ObjectBlobStore {
    instance_store: Arc<dyn InstanceStore>,
    object_store: Arc<dyn ObjectStore>,
}

impl std::fmt::Debug for ObjectBlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectBlobStore")
            .field("instance_store", &self.instance_store.target())
            .field("object_store", &self.object_store.to_string())
            .finish()
    }
}

impl ObjectBlobStore {
    /// Creates an [`ObjectBlobStore`] from an explicit metadata store and object store.
    pub fn new(
        instance_store: Arc<dyn InstanceStore>,
        object_store: Arc<dyn ObjectStore>,
    ) -> Self {
        Self {
            instance_store,
            object_store,
        }
    }

    /// Creates an in-memory [`ObjectBlobStore`] backed by [`InMemory`].
    pub fn in_memory(instance_store: Arc<dyn InstanceStore>) -> Self {
        Self::new(instance_store, Arc::new(InMemory::new()))
    }

    /// Creates a local filesystem [`ObjectBlobStore`] rooted at `root`, creating the directory if needed.
    pub fn local_dir(
        instance_store: Arc<dyn InstanceStore>,
        root: impl AsRef<Path>,
    ) -> anyhow::Result<Self> {
        let root_path = root.as_ref();
        std::fs::create_dir_all(root_path).with_context(|| {
            format!("failed to create blob root directory {}", root_path.display())
        })?;
        let local = LocalFileSystem::new_with_prefix(root_path).with_context(|| {
            format!(
                "failed to open LocalFileSystem object store at {}",
                root_path.display()
            )
        })?;
        Ok(Self::new(instance_store, Arc::new(local)))
    }

    /// Returns the underlying [`ObjectStore`] handle.
    pub fn object_store(&self) -> &Arc<dyn ObjectStore> {
        &self.object_store
    }

    /// Stores raw bytes under `(machine_id, instance_id)` with magic-byte MIME detection,
    /// indexing metadata in [`InstanceStore`]. On metadata insert failure, removes the
    /// uploaded object from [`ObjectStore`] before returning the error.
    pub async fn put(
        &self,
        machine_id: &str,
        instance_id: &str,
        filename: &str,
        declared_content_type: Option<&str>,
        bytes: &[u8],
    ) -> anyhow::Result<BlobRef> {
        let safe_name = sanitize_upload_filename(filename);
        let mime = detect_mime(Some(&safe_name), declared_content_type, bytes);
        let blob_id = new_blob_id();
        let sha256 = sha256_hex(bytes);
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let key = build_object_key(machine_id, instance_id, &blob_id);

        let payload = PutPayload::from_bytes(Bytes::copy_from_slice(bytes));
        self.object_store
            .put(&key, payload)
            .await
            .with_context(|| format!("failed to put blob object `{key}`"))?;

        let blob_ref = BlobRef {
            blob_id,
            sha256,
            name: safe_name,
            mime,
            size,
            path: None,
        };
        let record = StoredBlobMeta {
            machine_id: machine_id.to_owned(),
            instance_id: instance_id.to_owned(),
            object_key: key.to_string(),
            created_at_ms: now_epoch_ms(),
            blob_ref: blob_ref.clone(),
        };

        if let Err(err) = self.instance_store.insert_blob(&record) {
            let _ = self.object_store.delete(&key).await;
            return Err(err).context("failed to index blob metadata in InstanceStore");
        }

        Ok(blob_ref)
    }

    /// Reads metadata and raw bytes for `(machine_id, instance_id, blob_id)`, verifying
    /// the payload's SHA-256 against the indexed digest.
    pub async fn get(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<(BlobRef, Vec<u8>)>> {
        let Some(meta) = self
            .instance_store
            .get_blob(machine_id, instance_id, blob_id)?
        else {
            return Ok(None);
        };
        let key = ObjectPath::parse(&meta.object_key)
            .with_context(|| format!("invalid stored object key `{}`", meta.object_key))?;
        let get_result = match self.object_store.get(&key).await {
            Ok(res) => res,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read blob object `{key}`"));
            }
        };
        let bytes = get_result
            .bytes()
            .await
            .with_context(|| format!("failed to stream blob object `{key}`"))?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != meta.blob_ref.sha256 {
            bail!(
                "blob integrity mismatch for `{machine_id}/{instance_id}/{blob_id}`: expected sha256 {}, got {}",
                meta.blob_ref.sha256,
                actual_sha
            );
        }
        Ok(Some((meta.blob_ref, bytes.to_vec())))
    }

    /// Lists indexed [`BlobRef`] handles scoped to `(machine_id, instance_id)`.
    /// Queries [`InstanceStore`] directly with zero [`ObjectStore`] calls.
    pub async fn list(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<BlobRef>> {
        Ok(self
            .instance_store
            .list_blobs(machine_id, instance_id)?
            .into_iter()
            .map(|m| m.blob_ref)
            .collect())
    }

    /// Returns indexed metadata for `(machine_id, instance_id, blob_id)`, or `None` if absent.
    pub async fn metadata(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<BlobRef>> {
        Ok(self
            .instance_store
            .get_blob(machine_id, instance_id, blob_id)?
            .map(|m| m.blob_ref))
    }

    /// Deletes one blob from both [`ObjectStore`] and [`InstanceStore`], returning `true` if indexed.
    pub async fn delete(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool> {
        let Some(meta) = self
            .instance_store
            .get_blob(machine_id, instance_id, blob_id)?
        else {
            return Ok(false);
        };
        let key = ObjectPath::parse(&meta.object_key)
            .with_context(|| format!("invalid stored object key `{}`", meta.object_key))?;
        match self.object_store.delete(&key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to delete blob object `{key}`"));
            }
        }
        self.instance_store
            .delete_blob(machine_id, instance_id, blob_id)
    }

    /// Deletes every blob scoped to `(machine_id, instance_id)` from [`ObjectStore`] and
    /// [`InstanceStore`], returning the count of metadata rows deleted.
    pub async fn delete_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize> {
        let metas = self.instance_store.list_blobs(machine_id, instance_id)?;
        for meta in &metas {
            let key = ObjectPath::parse(&meta.object_key)
                .with_context(|| format!("invalid stored object key `{}`", meta.object_key))?;
            match self.object_store.delete(&key).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to delete blob object `{key}`"));
                }
            }
        }
        self.instance_store
            .delete_blobs_for_instance(machine_id, instance_id)
    }

    /// Drains queued object keys from the durable `pending_blob_deletes` outbox in batches.
    ///
    /// Treats `object_store::Error::NotFound` as success and acknowledges a key in
    /// [`InstanceStore`] only after the raw object delete succeeds. Permanently invalid object
    /// keys are logged and acknowledged so they cannot head-of-line block valid entries. Keys
    /// whose deletion fails transiently remain in the outbox for retry.
    pub async fn drain_pending_deletes(&self) -> anyhow::Result<usize> {
        const BATCH_SIZE: usize = 1000;
        let mut total_drained = 0usize;
        loop {
            let keys = self.instance_store.list_pending_blob_deletes(BATCH_SIZE)?;
            if keys.is_empty() {
                break;
            }
            let batch_len = keys.len();
            let mut batch_progressed = 0usize;
            for raw_key in keys {
                let key = match ObjectPath::parse(&raw_key) {
                    Ok(k) => k,
                    Err(err) => {
                        eprintln!(
                            "[blob_store] quarantining invalid queued object key in pending_blob_deletes `{raw_key}`: {err}"
                        );
                        self.instance_store.ack_pending_blob_delete(&raw_key)?;
                        batch_progressed += 1;
                        continue;
                    }
                };
                match self.object_store.delete(&key).await {
                    Ok(()) | Err(object_store::Error::NotFound { .. }) => {
                        self.instance_store.ack_pending_blob_delete(&raw_key)?;
                        total_drained += 1;
                        batch_progressed += 1;
                    }
                    Err(err) => {
                        eprintln!(
                            "[blob_store] transient failure deleting queued blob `{raw_key}`: {err}"
                        );
                    }
                }
            }
            if batch_len < BATCH_SIZE || batch_progressed == 0 {
                break;
            }
        }
        Ok(total_drained)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures::TryStreamExt as _;
    use serde_json::Value;
    use tokio::task::JoinSet;

    use super::*;
    use crate::store::{InstanceSnapshot, InstanceStatus, SqliteStore};

    fn seed_instance(store: &dyn InstanceStore, machine: &str, id: &str) {
        store
            .insert_new_instance(&InstanceSnapshot {
                machine: machine.to_owned(),
                id: id.to_owned(),
                status: InstanceStatus::Waiting,
                done: false,
                active_states: vec!["idle".to_owned()],
                history: HashMap::new(),
                deep_history: HashMap::new(),
                pending_timers: Vec::new(),
                pending_raises: Vec::new(),
                next_wake_at_epoch_ms: None,
                context: Value::Null,
                output: Value::Null,
                error: None,
                created_at_ms: 100,
                updated_at_ms: 100,
            })
            .unwrap();
    }

    async fn list_all_object_keys(object_store: &Arc<dyn ObjectStore>) -> Vec<ObjectPath> {
        object_store
            .list(None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.location)
            .collect()
    }

    fn pseudo_random_bytes(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state & 0xff) as u8);
        }
        out
    }

    async fn run_backend_conformance(
        instance_store: Arc<dyn InstanceStore>,
        object_store: Arc<dyn ObjectStore>,
    ) {
        let blobs = ObjectBlobStore::new(Arc::clone(&instance_store), Arc::clone(&object_store));

        // 1. Seed instances for isolation and collision tests.
        for (m, id) in [
            ("m1", "shared-id"),
            ("m2", "shared-id"),
            ("a/b", "inst"),
            ("a_b", "inst"),
            (".", ".."),
            ("unicode-日本語", "id/with\\slash"),
        ] {
            seed_instance(instance_store.as_ref(), m, id);
        }

        // 2. Full CRUD lifecycle + path omission + MIME correction + filename sanitization.
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\x00m1";
        let r1 = blobs
            .put(
                "m1",
                "shared-id",
                "../../etc/fake.txt",
                Some("text/plain"),
                png,
            )
            .await
            .unwrap();
        assert_eq!(r1.name, "fake.txt");
        assert_eq!(r1.mime, "image/png");
        assert_eq!(r1.sha256, sha256_hex(png));
        assert_eq!(r1.size, png.len() as u64);
        assert!(r1.path.is_none());

        let r2 = blobs
            .put(
                "m2",
                "shared-id",
                r"C:\evil\file.png",
                Some("application/octet-stream"),
                b"plain text payload",
            )
            .await
            .unwrap();
        assert_eq!(r2.name, "file.png");
        assert_eq!(r2.mime, "text/plain");

        // >180-char filename preserves its extension.
        let long_name = format!("{}.docx", "a".repeat(220));
        let sanitized_long = sanitize_upload_filename(&long_name);
        assert!(sanitized_long.ends_with(".docx"), "got {sanitized_long}");
        assert!(sanitized_long.chars().count() <= 180);

        // scoped_segment caps long IDs and separates escaped IDs from literal safe IDs.
        let escaped = scoped_segment("a/b", "m");
        let literal = scoped_segment(&escaped, "m");
        assert_ne!(escaped, literal);
        assert!(scoped_segment(&"x".repeat(300), "m").len() <= 128);

        assert_eq!(blobs.metadata("m1", "shared-id", &r1.blob_id).await.unwrap(), Some(r1.clone()));
        assert!(blobs.metadata("m1", "shared-id", &r2.blob_id).await.unwrap().is_none());
        assert_eq!(blobs.list("m1", "shared-id").await.unwrap(), vec![r1.clone()]);
        assert_eq!(blobs.list("m2", "shared-id").await.unwrap(), vec![r2.clone()]);
        assert_eq!(
            blobs.get("m1", "shared-id", &r1.blob_id).await.unwrap(),
            Some((r1.clone(), png.to_vec()))
        );
        assert!(blobs.get("m1", "shared-id", &r2.blob_id).await.unwrap().is_none());

        // Sanitization edge cases: control chars, null bytes, all-dots, >180 chars.
        let ctrl = blobs
            .put("m1", "shared-id", "bad\0name\n\t.txt", None, b"ctrl")
            .await
            .unwrap();
        assert_eq!(ctrl.name, "badname.txt");
        let dots = blobs
            .put("m1", "shared-id", "...", None, b"dots")
            .await
            .unwrap();
        assert_eq!(dots.name, "upload.bin");
        let long_name = format!("{}.bin", "a".repeat(300));
        let long = blobs
            .put("m1", "shared-id", &long_name, None, b"long")
            .await
            .unwrap();
        assert_eq!(long.name.chars().count(), 180);

        // 3. Collision resistance across tricky scope identifiers.
        let c1 = blobs
            .put("a/b", "inst", "one.txt", Some("text/plain"), b"first")
            .await
            .unwrap();
        let c2 = blobs
            .put("a_b", "inst", "two.txt", Some("text/plain"), b"second")
            .await
            .unwrap();
        let c3 = blobs
            .put(".", "..", "dot.txt", Some("text/plain"), b"dots")
            .await
            .unwrap();
        let c4 = blobs
            .put(
                "unicode-日本語",
                "id/with\\slash",
                "uni.txt",
                Some("text/plain"),
                b"uni",
            )
            .await
            .unwrap();
        assert_eq!(blobs.list("a/b", "inst").await.unwrap(), vec![c1.clone()]);
        assert_eq!(blobs.list("a_b", "inst").await.unwrap(), vec![c2.clone()]);
        assert_eq!(blobs.list(".", "..").await.unwrap(), vec![c3.clone()]);
        assert_eq!(
            blobs.list("unicode-日本語", "id/with\\slash").await.unwrap(),
            vec![c4.clone()]
        );

        // 4. SHA-256 integrity verification catches direct object tampering.
        let r1_meta = instance_store
            .get_blob("m1", "shared-id", &r1.blob_id)
            .unwrap()
            .expect("meta exists");
        let r1_key = ObjectPath::parse(&r1_meta.object_key).unwrap();
        object_store
            .put(&r1_key, PutPayload::from_bytes(Bytes::from_static(b"TAMPERED")))
            .await
            .unwrap();
        let err = blobs
            .get("m1", "shared-id", &r1.blob_id)
            .await
            .expect_err("corrupted blob must fail integrity check");
        assert!(
            format!("{err:#}").contains("integrity mismatch"),
            "unexpected error: {err:#}"
        );

        // 5. Missing-object drift: list() still reads DB without touching object store,
        // get() returns Ok(None), delete() and delete_for_instance() succeed cleanly.
        object_store.delete(&r1_key).await.unwrap();
        assert!(
            blobs
                .list("m1", "shared-id")
                .await
                .unwrap()
                .iter()
                .any(|b| b.blob_id == r1.blob_id),
            "list() must rely purely on InstanceStore index"
        );
        assert!(
            blobs
                .get("m1", "shared-id", &r1.blob_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(blobs.delete("m1", "shared-id", &r1.blob_id).await.unwrap());
        assert!(!blobs.delete("m1", "shared-id", &r1.blob_id).await.unwrap());

        // Delete raw object for `ctrl` directly, then purge instance.
        let ctrl_key = ObjectPath::parse(
            &instance_store
                .get_blob("m1", "shared-id", &ctrl.blob_id)
                .unwrap()
                .unwrap()
                .object_key,
        )
        .unwrap();
        object_store.delete(&ctrl_key).await.unwrap();
        assert_eq!(blobs.delete_for_instance("m1", "shared-id").await.unwrap(), 3);
        assert!(blobs.list("m1", "shared-id").await.unwrap().is_empty());
        assert_eq!(blobs.list("m2", "shared-id").await.unwrap(), vec![r2.clone()]);

        // 6. DB-failure compensation: inserting for non-existent instance leaves zero leaked objects.
        let keys_before = list_all_object_keys(&object_store).await.len();
        let fk_err = blobs
            .put("no-such-machine", "no-such-inst", "leak.bin", None, b"leaked")
            .await
            .expect_err("missing parent instance must fail FK insert");
        assert!(format!("{fk_err:#}").contains("InstanceStore"));
        let keys_after = list_all_object_keys(&object_store).await.len();
        assert_eq!(keys_before, keys_after, "failed DB insert must roll back object");

        // 7. Large multi-MB binary blob round-trip.
        let large = pseudo_random_bytes(2 * 1024 * 1024);
        let large_ref = blobs
            .put("m2", "shared-id", "big.bin", Some("application/octet-stream"), &large)
            .await
            .unwrap();
        assert_eq!(large_ref.size, large.len() as u64);
        assert_eq!(large_ref.sha256, sha256_hex(&large));
        let (got_ref, got_bytes) = blobs
            .get("m2", "shared-id", &large_ref.blob_id)
            .await
            .unwrap()
            .expect("large blob exists");
        assert_eq!(got_ref, large_ref);
        assert_eq!(got_bytes, large);

        // 8. Concurrent parallel uploads + reads across 2 machines (20 blobs total).
        let mut set = JoinSet::new();
        for idx in 0..20usize {
            let b = blobs.clone();
            let machine = if idx % 2 == 0 { "a/b" } else { "a_b" };
            set.spawn(async move {
                let data = format!("concurrent-payload-{idx}").into_bytes();
                let r = b
                    .put(machine, "inst", &format!("f{idx}.txt"), Some("text/plain"), &data)
                    .await
                    .unwrap();
                (machine, r, data)
            });
        }
        let mut uploaded = Vec::new();
        while let Some(res) = set.join_next().await {
            uploaded.push(res.unwrap());
        }
        assert_eq!(uploaded.len(), 20);
        // 1 initial + 10 concurrent per machine.
        assert_eq!(blobs.list("a/b", "inst").await.unwrap().len(), 11);
        assert_eq!(blobs.list("a_b", "inst").await.unwrap().len(), 11);
        for (machine, r, expected) in uploaded {
            let (_, got) = blobs.get(machine, "inst", &r.blob_id).await.unwrap().unwrap();
            assert_eq!(got, expected);
        }
        assert_eq!(blobs.delete_for_instance("a/b", "inst").await.unwrap(), 11);
        assert_eq!(blobs.list("a_b", "inst").await.unwrap().len(), 11);
    }

    #[tokio::test]
    async fn object_blob_store_in_memory_conformance() {
        let store: Arc<dyn InstanceStore> = Arc::new(SqliteStore::open(":memory:").unwrap());
        let obj: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        run_backend_conformance(store, obj).await;
    }

    #[tokio::test]
    async fn object_blob_store_local_dir_conformance() {
        let root = std::env::temp_dir().join(format!("starness_obj_local_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn InstanceStore> = Arc::new(SqliteStore::open(":memory:").unwrap());
        let obj: Arc<dyn ObjectStore> = Arc::new(LocalFileSystem::new_with_prefix(&root).unwrap());
        run_backend_conformance(store, obj).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn object_blob_store_local_dir_persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!("starness_obj_persist_{}", Uuid::new_v4()));
        let db_path = dir.join("serve.db");
        let blob_root = default_blob_root_for_db(db_path.to_str().unwrap());

        let payload = b"\x89PNG\r\n\x1a\npersisted-across-restart";
        let created = {
            let store: Arc<dyn InstanceStore> =
                Arc::new(SqliteStore::open(db_path.to_str().unwrap()).unwrap());
            seed_instance(store.as_ref(), "m1", "i1");
            let blobs = ObjectBlobStore::local_dir(store, &blob_root).unwrap();
            blobs
                .put("m1", "i1", "shot.txt", Some("text/plain"), payload)
                .await
                .unwrap()
        };

        assert!(created.path.is_none());
        assert_eq!(created.mime, "image/png");

        // Reopen both SQLite and LocalFileSystem against the same paths.
        let store2: Arc<dyn InstanceStore> =
            Arc::new(SqliteStore::open(db_path.to_str().unwrap()).unwrap());
        let blobs2 = ObjectBlobStore::local_dir(store2, &blob_root).unwrap();
        assert_eq!(blobs2.list("m1", "i1").await.unwrap(), vec![created.clone()]);
        assert_eq!(
            blobs2.metadata("m1", "i1", &created.blob_id).await.unwrap(),
            Some(created.clone())
        );
        let (_, bytes) = blobs2
            .get("m1", "i1", &created.blob_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, payload);
        assert_eq!(blobs2.delete_for_instance("m1", "i1").await.unwrap(), 1);
        assert!(list_all_object_keys(blobs2.object_store()).await.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blob_ref_omits_none_path_and_round_trips() {
        let bare = BlobRef {
            blob_id: "abc123".to_owned(),
            sha256: "deadbeef".to_owned(),
            name: "doc.pdf".to_owned(),
            mime: "application/pdf".to_owned(),
            size: 42,
            path: None,
        };
        let bare_json = serde_json::to_value(&bare).expect("serialize");
        assert!(bare_json.get("path").is_none());
        let decoded: BlobRef = serde_json::from_value(bare_json).expect("deserialize");
        assert_eq!(decoded, bare);

        let with_path = BlobRef {
            path: Some("/tmp/blobs/abc123-doc.pdf".to_owned()),
            ..bare
        };
        let path_json = serde_json::to_value(&with_path).expect("serialize with path");
        assert_eq!(path_json["path"], "/tmp/blobs/abc123-doc.pdf");
    }

    #[derive(Debug)]
    struct FlakyDeleteObjectStore {
        inner: Arc<dyn ObjectStore>,
        fail_deletes: Arc<std::sync::atomic::AtomicBool>,
    }

    impl std::fmt::Display for FlakyDeleteObjectStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "FlakyDeleteObjectStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for FlakyDeleteObjectStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures::stream::BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<ObjectPath>> {
            use futures::StreamExt as _;
            let inner = Arc::clone(&self.inner);
            let fail = Arc::clone(&self.fail_deletes);
            locations
                .then(move |res| {
                    let inner = Arc::clone(&inner);
                    let fail = Arc::clone(&fail);
                    async move {
                        let loc = res?;
                        if fail.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(object_store::Error::Generic {
                                store: "flaky",
                                source: Box::new(std::io::Error::other(
                                    "simulated transient S3 error",
                                )),
                            });
                        }
                        inner.delete(&loc).await?;
                        Ok(loc)
                    }
                })
                .boxed()
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn drain_pending_deletes_retries_transient_failures_and_acks_not_found() {
        let store: Arc<dyn InstanceStore> = Arc::new(SqliteStore::open(":memory:").unwrap());
        seed_instance(store.as_ref(), "m1", "i1");

        let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let fail_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let obj: Arc<dyn ObjectStore> = Arc::new(FlakyDeleteObjectStore {
            inner: Arc::clone(&mem),
            fail_deletes: Arc::clone(&fail_flag),
        });
        let blobs = ObjectBlobStore::new(Arc::clone(&store), obj);

        let b1 = blobs
            .put("m1", "i1", "a.bin", None, b"payload-a")
            .await
            .unwrap();
        let b2 = blobs
            .put("m1", "i1", "b.bin", None, b"payload-b")
            .await
            .unwrap();

        // Remove b2's raw object beforehand to confirm NotFound is treated as success.
        let b2_key = ObjectPath::parse(
            &store
                .get_blob("m1", "i1", &b2.blob_id)
                .unwrap()
                .unwrap()
                .object_key,
        )
        .unwrap();
        mem.delete(&b2_key).await.unwrap();

        let mut snap = store.get_instance("m1", "i1").unwrap().unwrap();
        snap.status = crate::InstanceStatus::Completed;
        snap.done = true;
        store.upsert_instance(&snap).unwrap();

        let queued = match store
            .purge_instance_and_queue_blob_deletes("m1", "i1")
            .unwrap()
        {
            crate::store::PurgeOutcome::Purged(keys) => keys,
            other => panic!("expected Purged, got {other:?}"),
        };
        assert_eq!(queued.len(), 2);
        assert!(b1.blob_id != b2.blob_id);

        // First drain fails transiently; both keys stay queued and raw object still exists.
        assert_eq!(blobs.drain_pending_deletes().await.unwrap(), 0);
        assert_eq!(store.list_pending_blob_deletes(100).unwrap().len(), 2);
        assert_eq!(list_all_object_keys(&mem).await.len(), 1);

        // Flip healthy: second drain deletes b1, treats b2 as NotFound success, clears outbox.
        fail_flag.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(blobs.drain_pending_deletes().await.unwrap(), 2);
        assert!(store.list_pending_blob_deletes(100).unwrap().is_empty());
        assert!(list_all_object_keys(&mem).await.is_empty());
    }
}
