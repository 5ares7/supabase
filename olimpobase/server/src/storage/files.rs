//! The file backend: `objects/<xx>/<object id>.<version>` under the storage
//! root. A version is immutable once written, which makes copies hard links.

use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use super::error::StorageError;

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

/// A file being received. Removed on drop unless it was persisted.
pub struct Incoming {
    path: PathBuf,
    file: fs::File,
    hasher: Sha256,
    size: u64,
    limit: u64,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // After a successful rename there is nothing left to remove.
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%err, "could not remove temporary upload");
        }
    }
}

/// A fully received and durable file, not yet part of any object.
pub struct Received {
    incoming: Incoming,
    pub size: u64,
    pub etag: String,
}

impl Incoming {
    pub async fn push(&mut self, chunk: &[u8]) -> Result<(), StorageError> {
        self.size += chunk.len() as u64;
        if self.size > self.limit {
            return Err(StorageError::too_large());
        }
        self.hasher.update(chunk);
        self.file.write_all(chunk).await?;
        Ok(())
    }

    pub async fn finish(mut self) -> Result<Received, StorageError> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        let etag = format!("\"{}\"", hex::encode(&std::mem::take(&mut self.hasher).finalize()[..16]));
        Ok(Received { size: self.size, etag, incoming: self })
    }
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self { root: root.to_owned() }
    }

    fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn path(&self, object: Uuid, version: Uuid) -> PathBuf {
        let id = object.to_string();
        // Versions sit directly in a shard that is never removed: a directory
        // per object would have to be deleted while another request writes it.
        self.root.join("objects").join(&id[..2]).join(format!("{id}.{version}"))
    }

    /// Start receiving a file of at most `limit` bytes.
    pub async fn receive(&self, limit: u64) -> Result<Incoming, StorageError> {
        fs::create_dir_all(self.tmp()).await?;
        let path = self.tmp().join(Uuid::new_v4().to_string());
        let file = fs::OpenOptions::new().write(true).create_new(true).open(&path).await?;
        Ok(Incoming { path, file, hasher: Sha256::new(), size: 0, limit })
    }

    /// Atomically move a received file into place.
    pub async fn persist(&self, received: &Received, object: Uuid, version: Uuid) -> Result<(), StorageError> {
        let target = self.path(object, version);
        let directory = self.prepare(&target).await?;
        fs::rename(&received.incoming.path, &target).await?;
        sync_directory(directory).await
    }

    /// Create `to` as another name for the contents of `from`.
    pub async fn link(&self, from: (Uuid, Uuid), to: (Uuid, Uuid)) -> Result<(), StorageError> {
        let target = self.path(to.0, to.1);
        let directory = self.prepare(&target).await?;
        fs::hard_link(self.path(from.0, from.1), &target).await.map_err(|err| missing(err, from.0))?;
        sync_directory(directory).await
    }

    pub async fn open(&self, object: Uuid, version: Uuid) -> Result<fs::File, StorageError> {
        fs::File::open(self.path(object, version)).await.map_err(|err| missing(err, object))
    }

    async fn prepare<'a>(&self, target: &'a Path) -> Result<&'a Path, StorageError> {
        let directory = target.parent().ok_or_else(StorageError::internal)?;
        fs::create_dir_all(directory).await?;
        Ok(directory)
    }

    /// Best effort removal of a version no row refers to any more.
    pub async fn remove(&self, object: Uuid, version: Uuid) {
        let path = self.path(object, version);
        match fs::remove_file(&path).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(%err, %object, "could not remove object file"),
        }
    }

    /// Remove temporary files older than `age`.
    pub async fn sweep(&self, age: Duration) -> io::Result<()> {
        let mut entries = match fs::read_dir(self.tmp()).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let now = SystemTime::now();
        while let Some(entry) = entries.next_entry().await? {
            let modified = entry.metadata().await?.modified()?;
            if now.duration_since(modified).is_ok_and(|old| old >= age) {
                fs::remove_file(entry.path()).await?;
            }
        }
        Ok(())
    }
}

/// A row whose file is gone is reported as absent; anything else is a fault.
fn missing(err: io::Error, object: Uuid) -> StorageError {
    if err.kind() == io::ErrorKind::NotFound {
        tracing::warn!(%object, "object file is missing");
        StorageError::not_found("Object")
    } else {
        err.into()
    }
}

/// A rename is only durable once its directory is.
async fn sync_directory(directory: &Path) -> Result<(), StorageError> {
    fs::File::open(directory).await?.sync_all().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enforces_the_limit_and_leaves_no_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut incoming = store.receive(4).await.unwrap();
        incoming.push(b"1234").await.unwrap();
        assert!(incoming.push(b"5").await.is_err());
        drop(incoming);
        assert_eq!(std::fs::read_dir(root.path().join("tmp")).unwrap().count(), 0);

        let mut incoming = store.receive(4).await.unwrap();
        incoming.push(b"abcd").await.unwrap();
        let received = incoming.finish().await.unwrap();
        let (id, version) = (Uuid::new_v4(), Uuid::new_v4());
        store.persist(&received, id, version).await.unwrap();
        drop(received);
        assert_eq!(std::fs::read(store.path(id, version)).unwrap(), b"abcd");
        store.remove(id, version).await;
        assert!(!store.path(id, version).exists());
    }

    /// Deleting one version while another of the same object is being written
    /// must not break the write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn removal_never_disturbs_a_concurrent_write() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let id = Uuid::new_v4();
        let churn = || {
            let store = store.clone();
            tokio::spawn(async move {
                for _ in 0..300 {
                    let version = Uuid::new_v4();
                    let received = store.receive(1).await.unwrap().finish().await.unwrap();
                    store.persist(&received, id, version).await.expect("persist");
                    store.remove(id, version).await;
                }
            })
        };
        for task in [churn(), churn(), churn(), churn()] {
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn sweeps_only_stale_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let incoming = store.receive(10).await.unwrap();
        store.sweep(Duration::from_secs(3600)).await.unwrap();
        assert!(incoming.path.exists());
        store.sweep(Duration::ZERO).await.unwrap();
        assert!(!incoming.path.exists());
    }
}
