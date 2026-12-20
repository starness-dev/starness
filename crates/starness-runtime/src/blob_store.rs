//! Durable, instance-scoped blob storage decoupled from [`crate::InstanceStore`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use starness_ir::BlobRef;
use uuid::Uuid;

/// Async object/blob storage backend decoupled from SQLite and [`crate::InstanceStore`].
///
/// Every operation is strictly scoped by `(machine_id, instance_id)` so two
/// machines sharing an `instance_id` never collide or purge each other's blobs.
#[async_trait]
pub trait BlobStore: Send + Sync + std::fmt::Debug {
    /// Stores raw bytes under `(machine_id, instance_id)`, returning its durable [`BlobRef`].
    async fn put(
        &self,
        machine_id: &str,
        instance_id: &str,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> anyhow::Result<BlobRef>;

    /// Reads raw bytes for `(machine_id, instance_id, blob_id)`, or `None` if absent.
    async fn get(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<Vec<u8>>>;

    /// Lists durable [`BlobRef`] handles scoped to `(machine_id, instance_id)`.
    async fn list(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<BlobRef>>;

    /// Returns metadata for `(machine_id, instance_id, blob_id)`, or `None` if absent.
    async fn metadata(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<BlobRef>>;

    /// Deletes one blob scoped to `(machine_id, instance_id)`, returning `true` if it existed.
    async fn delete(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool>;

    /// Deletes every blob scoped to `(machine_id, instance_id)`, returning the count deleted.
    async fn delete_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize>;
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
        "upload.bin".to_owned()
    } else {
        trimmed.chars().take(180).collect()
    }
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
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

fn scoped_segment(raw: &str, fallback: &str) -> String {
    let is_safe = !raw.is_empty()
        && raw != "."
        && raw != ".."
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
        fallback
    } else {
        &sanitized
    };
    let hash = sha256_hex(raw.as_bytes());
    format!("{prefix}-{}", &hash[..12])
}

type BlobBucket = IndexMap<String, (BlobRef, Vec<u8>)>;
type BlobBuckets = HashMap<(String, String), BlobBucket>;

/// In-memory [`BlobStore`] default for tests, `starness run`, and `:memory:` serves.
///
/// Sets `BlobRef::path` to `None`.
#[derive(Debug, Default)]
pub struct MemoryBlobStore {
    buckets: Mutex<BlobBuckets>,
}

impl MemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put(
        &self,
        machine_id: &str,
        instance_id: &str,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> anyhow::Result<BlobRef> {
        let blob_id = new_blob_id();
        let blob_ref = BlobRef {
            blob_id: blob_id.clone(),
            sha256: sha256_hex(bytes),
            name: sanitize_upload_filename(filename),
            mime: mime.to_owned(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            path: None,
        };
        let mut guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entry((machine_id.to_owned(), instance_id.to_owned()))
            .or_default()
            .insert(blob_id, (blob_ref.clone(), bytes.to_vec()));
        Ok(blob_ref)
    }

    async fn get(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&(machine_id.to_owned(), instance_id.to_owned()))
            .and_then(|m| m.get(blob_id))
            .map(|(_, bytes)| bytes.clone()))
    }

    async fn list(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<BlobRef>> {
        let guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&(machine_id.to_owned(), instance_id.to_owned()))
            .map(|m| m.values().map(|(r, _)| r.clone()).collect())
            .unwrap_or_default())
    }

    async fn metadata(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<BlobRef>> {
        let guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&(machine_id.to_owned(), instance_id.to_owned()))
            .and_then(|m| m.get(blob_id))
            .map(|(r, _)| r.clone()))
    }

    async fn delete(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool> {
        let mut guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (machine_id.to_owned(), instance_id.to_owned());
        let removed = guard
            .get_mut(&key)
            .and_then(|m| m.shift_remove(blob_id))
            .is_some();
        if guard.get(&key).is_some_and(IndexMap::is_empty) {
            guard.remove(&key);
        }
        Ok(removed)
    }

    async fn delete_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize> {
        let mut guard = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .remove(&(machine_id.to_owned(), instance_id.to_owned()))
            .map(|m| m.len())
            .unwrap_or(0))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalBlobMeta {
    machine_id: String,
    instance_id: String,
    created_at_ms: u64,
    blob_ref: BlobRef,
}

/// Filesystem-backed [`BlobStore`] scoped by `(machine_id, instance_id)` with sidecar metadata.
///
/// Layout: `<root>/<machine_seg>/<instance_seg>/<blob_id>-<safe_name>` plus `<blob_id>.meta.json`.
#[derive(Debug, Clone)]
pub struct LocalDirBlobStore {
    root: PathBuf,
}

impl LocalDirBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn instance_dir(&self, machine_id: &str, instance_id: &str) -> PathBuf {
        self.root
            .join(scoped_segment(machine_id, "machine"))
            .join(scoped_segment(instance_id, "instance"))
    }

    fn meta_path(&self, dir: &Path, blob_id: &str) -> PathBuf {
        dir.join(format!("{}.meta.json", scoped_segment(blob_id, "blob")))
    }

    async fn read_meta(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<(LocalBlobMeta, PathBuf)>> {
        let dir = self.instance_dir(machine_id, instance_id);
        let meta_path = self.meta_path(&dir, blob_id);
        let raw = match tokio::fs::read(&meta_path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to read blob metadata {}", meta_path.display())
                });
            }
        };
        let meta: LocalBlobMeta = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse blob metadata {}", meta_path.display()))?;
        if meta.machine_id != machine_id || meta.instance_id != instance_id {
            return Ok(None);
        }
        Ok(Some((meta, meta_path)))
    }

    async fn try_remove_empty_dirs(&self, dir: &Path) {
        let _ = tokio::fs::remove_dir(dir).await;
        if let Some(parent) = dir.parent()
            && parent != self.root
            && parent.starts_with(&self.root)
        {
            let _ = tokio::fs::remove_dir(parent).await;
        }
    }
}

#[async_trait]
impl BlobStore for LocalDirBlobStore {
    async fn put(
        &self,
        machine_id: &str,
        instance_id: &str,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> anyhow::Result<BlobRef> {
        let safe_name = sanitize_upload_filename(filename);
        let blob_id = new_blob_id();
        let dir = self.instance_dir(machine_id, instance_id);
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("failed to create blob dir {}", dir.display()))?;

        let data_path = dir.join(format!("{blob_id}-{safe_name}"));
        tokio::fs::write(&data_path, bytes)
            .await
            .with_context(|| format!("failed to write blob file {}", data_path.display()))?;

        let blob_ref = BlobRef {
            blob_id: blob_id.clone(),
            sha256: sha256_hex(bytes),
            name: safe_name,
            mime: mime.to_owned(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            path: Some(data_path.to_string_lossy().into_owned()),
        };
        let meta = LocalBlobMeta {
            machine_id: machine_id.to_owned(),
            instance_id: instance_id.to_owned(),
            created_at_ms: now_epoch_ms(),
            blob_ref: blob_ref.clone(),
        };
        let meta_path = self.meta_path(&dir, &blob_id);
        let meta_bytes = serde_json::to_vec(&meta)?;
        if let Err(err) = tokio::fs::write(&meta_path, meta_bytes).await {
            let _ = tokio::fs::remove_file(&data_path).await;
            return Err(err).with_context(|| {
                format!("failed to write blob metadata {}", meta_path.display())
            });
        }

        Ok(blob_ref)
    }

    async fn get(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let Some((meta, _)) = self.read_meta(machine_id, instance_id, blob_id).await? else {
            return Ok(None);
        };
        let Some(path) = meta.blob_ref.path else {
            return Ok(None);
        };
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to read blob file {path}")),
        }
    }

    async fn list(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<Vec<BlobRef>> {
        let dir = self.instance_dir(machine_id, instance_id);
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read blob dir {}", dir.display()));
            }
        };

        let mut metas = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".meta.json") {
                continue;
            }
            let raw = match tokio::fs::read(&path).await {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("failed to read blob metadata {}", path.display()));
                }
            };
            let meta: LocalBlobMeta = serde_json::from_slice(&raw)
                .with_context(|| format!("failed to parse blob metadata {}", path.display()))?;
            if meta.machine_id == machine_id && meta.instance_id == instance_id {
                metas.push(meta);
            }
        }
        metas.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.blob_ref.blob_id.cmp(&b.blob_ref.blob_id))
        });
        Ok(metas.into_iter().map(|m| m.blob_ref).collect())
    }

    async fn metadata(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<Option<BlobRef>> {
        Ok(self
            .read_meta(machine_id, instance_id, blob_id)
            .await?
            .map(|(m, _)| m.blob_ref))
    }

    async fn delete(
        &self,
        machine_id: &str,
        instance_id: &str,
        blob_id: &str,
    ) -> anyhow::Result<bool> {
        let Some((meta, meta_path)) = self.read_meta(machine_id, instance_id, blob_id).await?
        else {
            return Ok(false);
        };
        if let Some(path) = &meta.blob_ref.path {
            let _ = tokio::fs::remove_file(path).await;
        }
        let _ = tokio::fs::remove_file(&meta_path).await;
        let dir = self.instance_dir(machine_id, instance_id);
        self.try_remove_empty_dirs(&dir).await;
        Ok(true)
    }

    async fn delete_for_instance(
        &self,
        machine_id: &str,
        instance_id: &str,
    ) -> anyhow::Result<usize> {
        let blobs = self.list(machine_id, instance_id).await?;
        let dir = self.instance_dir(machine_id, instance_id);
        let mut count = 0usize;
        for blob in blobs {
            if let Some(path) = &blob.path {
                let _ = tokio::fs::remove_file(path).await;
            }
            let _ = tokio::fs::remove_file(self.meta_path(&dir, &blob.blob_id)).await;
            count += 1;
        }
        self.try_remove_empty_dirs(&dir).await;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_blob_store_isolates_machines_and_omits_path() {
        let store = MemoryBlobStore::new();
        let bytes1 = b"\x89PNG\r\n\x1a\nm1-data";
        let bytes2 = b"m2-secret-bytes";

        let r1 = store
            .put("m1", "shared-id", "shot.png", "image/png", bytes1)
            .await
            .unwrap();
        let r2 = store
            .put("m2", "shared-id", "notes.txt", "text/plain", bytes2)
            .await
            .unwrap();

        assert!(r1.path.is_none());
        assert!(r2.path.is_none());
        assert_ne!(r1.blob_id, r2.blob_id);
        assert_eq!(r1.sha256, sha256_hex(bytes1));
        assert_eq!(r1.size, bytes1.len() as u64);

        assert_eq!(store.list("m1", "shared-id").await.unwrap(), vec![r1.clone()]);
        assert_eq!(store.list("m2", "shared-id").await.unwrap(), vec![r2.clone()]);
        assert!(
            store
                .get("m1", "shared-id", &r2.blob_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get("m1", "shared-id", &r1.blob_id).await.unwrap(),
            Some(bytes1.to_vec())
        );

        assert_eq!(store.delete_for_instance("m1", "shared-id").await.unwrap(), 1);
        assert!(store.list("m1", "shared-id").await.unwrap().is_empty());
        assert_eq!(store.list("m2", "shared-id").await.unwrap(), vec![r2.clone()]);
        assert_eq!(
            store.get("m2", "shared-id", &r2.blob_id).await.unwrap(),
            Some(bytes2.to_vec())
        );
    }

    #[tokio::test]
    async fn local_dir_blob_store_isolates_machines_round_trips_and_persists() {
        let root = std::env::temp_dir().join(format!("starness_blob_test_{}", Uuid::new_v4()));
        let store1 = LocalDirBlobStore::new(&root);
        let raw_m1 = b"\x89PNG\r\n\x1a\n\xff\x00m1";
        let raw_m2 = b"\x00\x01\x02m2-binary";

        let r1 = store1
            .put("m1", "shared-id", "../../evil/pic.png", "image/png", raw_m1)
            .await
            .unwrap();
        let r2 = store1
            .put("m2", "shared-id", "raw.bin", "application/octet-stream", raw_m2)
            .await
            .unwrap();

        assert_eq!(r1.name, "pic.png");
        let p1 = PathBuf::from(r1.path.as_deref().expect("local path present"));
        assert!(p1.starts_with(&root));
        assert!(p1.is_file());

        // Re-open store against same root to verify persistence across restarts.
        let store2 = LocalDirBlobStore::new(&root);
        let listed_m1 = store2.list("m1", "shared-id").await.unwrap();
        assert_eq!(listed_m1, vec![r1.clone()]);
        assert_eq!(
            store2.get("m1", "shared-id", &r1.blob_id).await.unwrap(),
            Some(raw_m1.to_vec())
        );
        assert!(
            store2
                .metadata("m1", "shared-id", &r2.blob_id)
                .await
                .unwrap()
                .is_none()
        );

        // Purging m1/shared-id must not affect m2/shared-id.
        assert_eq!(store2.delete_for_instance("m1", "shared-id").await.unwrap(), 1);
        assert!(!p1.exists());
        assert_eq!(
            store2.get("m2", "shared-id", &r2.blob_id).await.unwrap(),
            Some(raw_m2.to_vec())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_dir_blob_store_handles_sanitization_collisions() {
        let root = std::env::temp_dir().join(format!("starness_blob_coll_{}", Uuid::new_v4()));
        let store = LocalDirBlobStore::new(&root);
        let r1 = store
            .put("a/b", "inst", "one.txt", "text/plain", b"first")
            .await
            .unwrap();
        let r2 = store
            .put("a_b", "inst", "two.txt", "text/plain", b"second")
            .await
            .unwrap();
        assert_eq!(store.list("a/b", "inst").await.unwrap(), vec![r1.clone()]);
        assert_eq!(store.list("a_b", "inst").await.unwrap(), vec![r2.clone()]);
        store.delete_for_instance("a/b", "inst").await.unwrap();
        assert_eq!(
            store.get("a_b", "inst", &r2.blob_id).await.unwrap(),
            Some(b"second".to_vec())
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
