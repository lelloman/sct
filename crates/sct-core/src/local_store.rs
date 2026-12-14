//! Local immutable storage. Requires a private directory on a filesystem honoring
//! hard-link/create-new and file/directory fsync; no cross-device temporary files.
use crate::{
    backend::Adapter,
    error::{Error, Result, require},
    local_segments::{Location, Segments},
    payload::*,
};
use sct_protocol::{AdapterDocumentation, ErrorCode, ObservedHealth};
use serde::Deserialize;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    directory: PathBuf,
    #[serde(default)]
    headroom_bytes: u64,
    #[serde(default)]
    layout: Layout,
}
/// Where new objects go. Reads always find both: a destination that has a
/// `segments` directory is served from it whatever this says, so recovery and
/// older settings never miss an object. Releases without this setting refuse
/// to start with it instead of writing beside segments they cannot read.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// One file per object (`root/xx/digest/generation`).
    #[default]
    Files,
    /// Append-only segment files acknowledged per batch (`segments/`).
    Segments,
}
pub struct LocalAdapter;
pub struct LocalStore {
    directory: PathBuf,
    headroom: u64,
    pub(crate) segments: Segments,
}
pub(crate) fn io(e: std::io::Error) -> Error {
    Error(match e.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::StorageFull => ErrorCode::DestinationCapacity,
        _ => ErrorCode::DestinationUnavailable,
    })
}
impl LocalStore {
    pub fn new(directory: &Path, headroom: u64) -> Result<Self> {
        Self::with_layout(directory, headroom, Layout::Files)
    }
    pub fn with_layout(directory: &Path, headroom: u64, layout: Layout) -> Result<Self> {
        let directory = directory.canonicalize().map_err(io)?;
        require(directory.is_dir(), ErrorCode::InvalidRequest)?;
        Ok(Self {
            segments: Segments::new(&directory, layout == Layout::Segments),
            directory,
            headroom,
        })
    }
    fn path(&self, key: &ObjectKey) -> PathBuf {
        self.directory.join(key.path())
    }
    /// Replace the object's file with a durable empty tombstone.
    async fn delete_file(&self, key: &ObjectKey) -> Result<DeleteOutcome> {
        let path = self.path(key);
        tokio::task::spawn_blocking(move || {
            let parent = path.parent().unwrap();
            std::fs::create_dir_all(parent).map_err(io)?;
            let tombstone = path.with_extension(format!("delete-{}", uuid::Uuid::new_v4()));
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tombstone)
                .map_err(io)?;
            file.sync_all().map_err(io)?;
            std::fs::rename(&tombstone, &path).map_err(io)?;
            for p in [&path.with_extension("pending")] {
                match std::fs::remove_file(p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io(e)),
                }
            }
            if let Some(parent) = path.parent().filter(|p| p.exists()) {
                sync_directory(parent)?;
            }
            Ok(DeleteOutcome::Confirmed)
        })
        .await
        .map_err(|_| Error(ErrorCode::DestinationUnavailable))?
    }
}
impl Adapter for LocalAdapter {
    fn documentation(&self) -> AdapterDocumentation {
        AdapterDocumentation {
            kind: "local".into(),
            display_name: "Local filesystem".into(),
            acknowledgement: "Verified bytes; files: fsync file, no-replace hard link, fsync \
                directories; segments: append, fdatasync per batch, then acknowledge"
                .into(),
            consistency: "Local filesystem read-after-write".into(),
            durability: "Depends on filesystem and hardware honoring fsync".into(),
            deletion_and_capacity:
                "Durable empty tombstone and fsync; statvfs available bytes minus headroom".into(),
            limitations: vec![
                "Private service-owned directory; no external writers or symlink substitution"
                    .into(),
                "Temporary files must be on the destination filesystem".into(),
            ],
        }
    }
    fn validate(&self, settings: &serde_json::Value) -> Result<String> {
        let s: Settings = serde_json::from_value(settings.clone())?;
        let store = LocalStore::new(&s.directory, s.headroom_bytes)?;
        Ok(format!("local:{}", store.directory.display()))
    }
    fn probe(&self, settings: &serde_json::Value) -> ObservedHealth {
        if self.validate(settings).is_ok() {
            ObservedHealth::Reachable
        } else {
            ObservedHealth::Unavailable
        }
    }
    fn open(&self, settings: &serde_json::Value) -> Result<Arc<dyn ObjectStore>> {
        let s: Settings = serde_json::from_value(settings.clone())?;
        Ok(Arc::new(LocalStore::with_layout(
            &s.directory,
            s.headroom_bytes,
            s.layout,
        )?))
    }
}
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io)
}
fn read_existing(path: &Path, key: &ObjectKey, length: u64) -> Result<()> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(io)?
        .take(length + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    require(
        bytes.len() as u64 == length && sct_protocol::digest(&bytes) == key.digest.as_str(),
        ErrorCode::IntegrityFailure,
    )
}
impl ObjectStore for LocalStore {
    fn put<'a>(&'a self, key: &'a ObjectKey, length: u64, body: Reader) -> IoFuture<'a, ()> {
        Box::pin(async move {
            let bytes = verified(body, key, length).await?;
            if let Some(segments) = self.segments.shared().await? {
                let path = key.path();
                let replace = match segments.lookup(&path) {
                    Some(Location::Tombstone { .. }) => {
                        return Err(Error(ErrorCode::IntegrityFailure));
                    }
                    Some(Location::Live { .. }) => {
                        let intact = match segments.read(&path).await? {
                            Some(r) => verified(r, key, length).await.is_ok(),
                            None => false,
                        };
                        if intact {
                            return Ok(());
                        }
                        // A record torn before its batch was acknowledged.
                        true
                    }
                    None => {
                        let file = self.path(key);
                        if tokio::fs::try_exists(&file).await.map_err(io)? {
                            let key = key.clone();
                            return tokio::task::spawn_blocking(move || {
                                read_existing(&file, &key, length)
                            })
                            .await
                            .map_err(|_| Error(ErrorCode::DestinationUnavailable))?;
                        }
                        false
                    }
                };
                require(
                    self.available().await?.is_some_and(|v| v >= length),
                    ErrorCode::DestinationCapacity,
                )?;
                return segments.put(path, bytes, replace).await;
            }
            if self.stat(key).await?.is_some() {
                verified(self.read(key).await?, key, length).await?;
                return Ok(());
            }
            require(
                self.available().await?.is_some_and(|v| v >= length),
                ErrorCode::DestinationCapacity,
            )?;
            let path = self.path(key);
            let base = self.directory.clone();
            let key = key.clone();
            tokio::task::spawn_blocking(move || {
                if path.exists() {
                    return read_existing(&path, &key, length);
                }
                let parent = path.parent().unwrap();
                std::fs::create_dir_all(parent).map_err(io)?;
                let temp = path.with_extension("pending");
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp)
                    .map_err(io)?;
                file.write_all(&bytes).map_err(io)?;
                file.sync_all().map_err(io)?;
                match std::fs::hard_link(&temp, &path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        read_existing(&path, &key, length)?
                    }
                    Err(e) => return Err(io(e)),
                }
                std::fs::remove_file(&temp).map_err(io)?;
                let mut directory = parent;
                loop {
                    sync_directory(directory)?;
                    if directory == base {
                        break;
                    }
                    directory = directory.parent().ok_or(Error(ErrorCode::InternalError))?;
                }
                Ok(())
            })
            .await
            .map_err(|_| Error(ErrorCode::DestinationUnavailable))?
        })
    }
    fn read<'a>(&'a self, key: &'a ObjectKey) -> IoFuture<'a, Reader> {
        Box::pin(async move {
            if let Some(segments) = self.segments.shared().await? {
                let path = key.path();
                match segments.lookup(&path) {
                    Some(Location::Tombstone { .. }) => return Err(Error(ErrorCode::NotFound)),
                    Some(Location::Live { .. }) => {
                        if let Some(reader) = segments.read(&path).await? {
                            return Ok(reader);
                        }
                        return Err(Error(ErrorCode::NotFound));
                    }
                    None => {}
                }
            }
            Ok(Box::pin(tokio::fs::File::open(self.path(key)).await.map_err(io)?) as Reader)
        })
    }
    fn stat<'a>(&'a self, key: &'a ObjectKey) -> IoFuture<'a, Option<u64>> {
        Box::pin(async move {
            if let Some(segments) = self.segments.shared().await? {
                match segments.lookup(&key.path()) {
                    Some(Location::Live { length, .. }) => return Ok(Some(length as u64)),
                    Some(Location::Tombstone { .. }) => return Ok(None),
                    None => {}
                }
            }
            match tokio::fs::metadata(self.path(key)).await {
                Ok(m) => Ok((m.len() > 0).then_some(m.len())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(io(e)),
            }
        })
    }
    fn delete<'a>(&'a self, key: &'a ObjectKey) -> IoFuture<'a, DeleteOutcome> {
        Box::pin(async move {
            if let Some(segments) = self.segments.shared().await? {
                let file = self.path(key);
                // An object written before segments keeps its file tombstone too.
                if tokio::fs::try_exists(&file).await.map_err(io)?
                    || tokio::fs::try_exists(file.with_extension("pending"))
                        .await
                        .map_err(io)?
                {
                    self.delete_file(key).await?;
                }
                segments.delete(key.path()).await?;
                return Ok(DeleteOutcome::Confirmed);
            }
            self.delete_file(key).await
        })
    }
    fn available(&self) -> IoFuture<'_, Option<u64>> {
        Box::pin(async move {
            let path = self.directory.clone();
            let headroom = self.headroom;
            tokio::task::spawn_blocking(move || {
                let s = rustix::fs::statvfs(&path)
                    .map_err(|_| Error(ErrorCode::DestinationUnavailable))?;
                Ok(Some(
                    s.f_bavail
                        .saturating_mul(s.f_frsize)
                        .saturating_sub(headroom),
                ))
            })
            .await
            .map_err(|_| Error(ErrorCode::DestinationUnavailable))?
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn real_filesystem_conformance_and_partial_cleanup() {
        let directory = std::env::temp_dir().join(format!("sct-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let store = LocalStore::new(&directory, 0).unwrap();
        crate::payload::tests::conformance(&store).await;
        let key = crate::payload::tests::key(b"retry", "interrupted");
        let path = store.path(&key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path.with_extension("pending"), b"ret").unwrap();
        assert!(store.put(&key, 5, reader(b"retry".to_vec())).await.is_err());
        store.delete(&key).await.unwrap();
        let key = crate::payload::tests::key(b"retry", "retry-new-generation");
        store.put(&key, 5, reader(b"retry".to_vec())).await.unwrap();
        let reopened = LocalStore::new(&directory, 0).unwrap();
        assert_eq!(
            verified(reopened.read(&key).await.unwrap(), &key, 5)
                .await
                .unwrap(),
            b"retry"
        );
        let full = LocalStore::new(&directory, u64::MAX).unwrap();
        assert_eq!(full.available().await.unwrap(), Some(0));
        assert!(
            full.put(
                &crate::payload::tests::key(b"x", "full"),
                1,
                reader(b"x".to_vec())
            )
            .await
            .is_err()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
