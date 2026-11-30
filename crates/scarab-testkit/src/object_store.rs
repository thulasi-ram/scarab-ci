//! InMemoryObjectStore: a blob store fake. The object store is a true
//! external, mocked at the port boundary per ADR-0017.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use scarab_storage::{ObjectStore, StorageError};

/// An in-process [`ObjectStore`] backed by a map. Stands in for S3/MinIO in
/// tests of the log pipeline and workspace CAS.
#[derive(Default)]
pub struct InMemoryObjectStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    /// Per-key last-modified (unix-ms) for GC tests; unset = 0 (ancient).
    modified: Mutex<HashMap<String, i64>>,
}

impl InMemoryObjectStore {
    pub fn new() -> Self {
        Self {
            blobs: Mutex::new(HashMap::new()),
            modified: Mutex::new(HashMap::new()),
        }
    }

    /// Set a key's last-modified time (what the GC grace window reads).
    pub fn set_modified(&self, key: &str, ms: i64) {
        self.modified.lock().unwrap().insert(key.to_string(), ms);
    }

    /// Number of stored objects (for assertions).
    pub fn len(&self) -> usize {
        self.blobs.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl ObjectStore for InMemoryObjectStore {
    async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.blobs
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or(StorageError::NotFound)
    }

    async fn put(&self, key: &str, data: Vec<u8>) -> Result<(), StorageError> {
        self.blobs.lock().unwrap().insert(key.to_string(), data);
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        self.blobs.lock().unwrap().remove(key);
        Ok(())
    }
    async fn list_objects(
        &self,
        prefix: &str,
    ) -> Result<Vec<scarab_storage::StoredObject>, StorageError> {
        let objects = self.blobs.lock().unwrap();
        let modified = self.modified.lock().unwrap();
        Ok(objects
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| scarab_storage::StoredObject {
                key: k.clone(),
                modified_ms: modified.get(k).copied().unwrap_or(0),
                size: v.len() as u64,
            })
            .collect())
    }
}
