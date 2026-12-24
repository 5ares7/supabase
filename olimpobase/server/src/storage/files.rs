//! The file backend: `objects/<xx>/<object id>.<version>` under the storage
//! root. A version is immutable once written, which makes copies hard links.

use std::{
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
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

    /// Partial files of resumable and multipart uploads. They live apart from
    /// `tmp`, whose sweep would reclaim an upload that is merely slow.
    pub fn partials(&self) -> PathBuf {
        self.root.join("partial")
    }

    pub fn partial(&self, upload: Uuid) -> PathBuf {
        self.partials().join(upload.to_string())
    }

    /// Start an empty partial file.
    pub async fn create_partial(&self, upload: Uuid) -> Result<(), StorageError> {
        fs::create_dir_all(self.partials()).await?;
        fs::OpenOptions::new().write(true).create_new(true).open(self.partial(upload)).await?;
        Ok(())
    }

    /// Best effort removal of a partial file.
    pub async fn remove_partial(&self, upload: Uuid) {
        match fs::remove_file(self.partial(upload)).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(%err, %upload, "could not remove partial upload"),
        }
    }

    /// Stage a complete file received in pieces. The stage is a second name for
    /// it, so a refused commit leaves the source ready for another attempt.
    pub async fn adopt(&self, source: &Path) -> Result<Received, StorageError> {
        fs::create_dir_all(self.tmp()).await?;
        let path = self.tmp().join(Uuid::new_v4().to_string());
        fs::hard_link(source, &path).await?;
        let file = fs::File::open(&path).await?;
        let mut incoming = Incoming { path, file, hasher: Sha256::new(), size: 0, limit: u64::MAX };
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = incoming.file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            incoming.hasher.update(&buffer[..read]);
            incoming.size += read as u64;
        }
        incoming.finish().await
    }

    /// Remove partial files older than `age`, left by a crash.
    pub async fn sweep_partials(&self, age: Duration) -> io::Result<()> {
        remove_older(&self.partials(), age).await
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
        remove_older(&self.tmp(), age).await
    }

    /// Versions on disk that have not changed for `age`. Change time, unlike
    /// modification time, is renewed when a copy links to old contents.
    pub async fn versions(&self, age: Duration) -> io::Result<Vec<(Uuid, Uuid)>> {
        let mut found = Vec::new();
        for shard in entries(&self.root.join("objects")).await? {
            for entry in entries(&shard.path()).await? {
                let name = entry.file_name();
                let Some(version) = name.to_str().and_then(parse_version) else { continue };
                if unchanged_for(&entry, age).await? {
                    found.push(version);
                }
            }
        }
        Ok(found)
    }

    /// Set aside a version that no row refers to. It is deleted only later, so
    /// pointing the server at the wrong database is recoverable.
    pub async fn quarantine(&self, object: Uuid, version: Uuid) -> io::Result<()> {
        fs::create_dir_all(self.quarantined()).await?;
        let target = self.quarantined().join(format!("{object}.{version}"));
        match fs::rename(self.path(object, version), target).await {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }

    /// Delete what has been in quarantine for `age`.
    pub async fn purge_quarantine(&self, age: Duration) -> io::Result<()> {
        remove_older(&self.quarantined(), age).await
    }

    fn quarantined(&self) -> PathBuf {
        self.root.join("quarantine")
    }
}

fn parse_version(name: &str) -> Option<(Uuid, Uuid)> {
    let (object, version) = name.split_once('.')?;
    Some((Uuid::parse_str(object).ok()?, Uuid::parse_str(version).ok()?))
}

/// The entries of a directory that may not exist yet.
async fn entries(directory: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut reader = match fs::read_dir(directory).await {
        Ok(reader) => reader,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    while let Some(entry) = reader.next_entry().await? {
        found.push(entry);
    }
    Ok(found)
}

/// `false` for a file that another task removed meanwhile.
async fn unchanged_for(entry: &fs::DirEntry, age: Duration) -> io::Result<bool> {
    let metadata = match entry.metadata().await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let seconds = u64::try_from(metadata.ctime()).unwrap_or(0);
    let nanos = u32::try_from(metadata.ctime_nsec()).unwrap_or(0);
    let changed = SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
    Ok(SystemTime::now().duration_since(changed).is_ok_and(|old| old >= age))
}

async fn remove_older(directory: &Path, age: Duration) -> io::Result<()> {
    for entry in entries(directory).await? {
        if unchanged_for(&entry, age).await? {
            match fs::remove_file(entry.path()).await {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
        }
    }
    Ok(())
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
