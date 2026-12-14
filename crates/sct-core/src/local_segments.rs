//! Append-only segment layout for the local adapter.
//!
//! One file per object costs a NAS several synchronous round trips per chunk
//! (create, write, commit, link, remove, directory syncs). Segments append many
//! objects to one file and acknowledge them together after a single data sync.
//!
//! - A segment is `segments/<sequence>-<suffix>.seg`: a magic line, then records.
//!   A record is a header (magic, kind, path length, data length, object path,
//!   truncated SHA-256 of the header) followed by the data. The object path is
//!   [`ObjectKey::path`], so a segment describes itself without the catalog.
//! - A sealed segment has `<name>.idx`: its current entries and a SHA-256
//!   trailer. Loading reads indexes and scans headers only of unsealed segments,
//!   stopping at the first torn record; nothing is written while loading, so a
//!   read-only mount can be opened.
//! - One writer thread per process appends, syncs and only then updates the
//!   in-memory index and acknowledges. A failed batch abandons its segment.
//!   Segment names carry a sequence: on load the last live record of a path
//!   wins and a tombstone always wins, so a delete can never be resurrected.
//! - Compaction copies the entries of a mostly dead sealed segment into the
//!   current one, syncs, then removes the old files. Until removal both copies
//!   hold the same bytes.
use crate::{
    error::{Error, Result},
    local_store::{io, sync_directory},
    payload::Reader,
};
use sct_protocol::ErrorCode;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, mpsc},
    time::Duration,
};

const SEGMENT_MAGIC: &[u8; 8] = b"SCTSEG1\n";
const INDEX_MAGIC: &[u8; 8] = b"SCTIDX1\n";
const RECORD_MAGIC: &[u8; 4] = b"SCTR";
const HEADER_FIXED: usize = 4 + 1 + 2 + 4;
const CHECKSUM: usize = 8;
const KIND_CHUNK: u8 = 1;
const KIND_TOMBSTONE: u8 = 2;
/// Segments close at this size; one chunk is at most 4 MiB.
const SEGMENT_TARGET: u64 = 256 << 20;
const BATCH_BYTES: usize = 64 << 20;
const BATCH_JOBS: usize = 64;
/// Compaction waits this long without writes before it runs.
const IDLE: Duration = Duration::from_millis(500);

fn record_overhead(path: &str) -> u64 {
    (HEADER_FIXED + path.len() + CHECKSUM) as u64
}
/// Bytes a referenced record occupies. Tombstones count: they must be kept.
fn weight(path: &str, location: Location) -> u64 {
    record_overhead(path)
        + match location {
            Location::Live { length, .. } => length as u64,
            Location::Tombstone { .. } => 0,
        }
}
fn header(kind: u8, path: &str, length: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(record_overhead(path) as usize);
    h.extend_from_slice(RECORD_MAGIC);
    h.push(kind);
    h.extend_from_slice(&(path.len() as u16).to_le_bytes());
    h.extend_from_slice(&length.to_le_bytes());
    h.extend_from_slice(path.as_bytes());
    let sum = Sha256::digest(&h);
    h.extend_from_slice(&sum[..CHECKSUM]);
    h
}
fn unavailable<T>(_: T) -> Error {
    Error(ErrorCode::DestinationUnavailable)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Location {
    /// `offset` is where the data starts.
    Live {
        segment: u32,
        offset: u64,
        length: u32,
    },
    Tombstone {
        segment: u32,
    },
}
impl Location {
    fn segment(self) -> u32 {
        match self {
            Location::Live { segment, .. } | Location::Tombstone { segment } => segment,
        }
    }
}
struct SegmentInfo {
    name: String,
    size: u64,
    /// Bytes of records the index still points at, tombstones included.
    live: u64,
    sealed: bool,
}
#[derive(Default)]
struct Index {
    entries: HashMap<Box<str>, Location>,
    /// Position is the segment id; removed segments stay as `None`.
    segments: Vec<Option<SegmentInfo>>,
    next_sequence: u64,
}
impl Index {
    fn segment(&mut self, id: u32) -> &mut SegmentInfo {
        self.segments[id as usize]
            .as_mut()
            .expect("indexed segment exists")
    }
    /// Loading order: a tombstone always wins, otherwise the last live record.
    fn load(&mut self, path: &str, location: Location) {
        match (self.entries.get(path), location) {
            (Some(Location::Tombstone { .. }), _) => {}
            _ => {
                self.entries.insert(path.into(), location);
            }
        }
    }
    /// Point `path` at a record just made durable and keep live byte counts.
    fn apply(&mut self, path: &str, location: Location) {
        if let Some(old) = self.entries.get(path).copied() {
            self.segment(old.segment()).live -= weight(path, old);
        }
        self.segment(location.segment()).live += weight(path, location);
        self.entries.insert(path.into(), location);
    }
    fn count_live(&mut self) {
        let mut live = vec![0u64; self.segments.len()];
        for (path, location) in &self.entries {
            live[location.segment() as usize] += weight(path, *location);
        }
        for (segment, bytes) in self.segments.iter_mut().zip(live) {
            if let Some(segment) = segment {
                segment.live = bytes;
            }
        }
    }
}

struct Loaded {
    kind: u8,
    path: String,
    offset: u64,
    length: u32,
}
fn read_index(path: &Path) -> std::io::Result<Vec<Loaded>> {
    let bytes = fs::read(path)?;
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "segment index");
    if bytes.len() < INDEX_MAGIC.len() + 32 || &bytes[..INDEX_MAGIC.len()] != INDEX_MAGIC {
        return Err(invalid());
    }
    let (body, trailer) = bytes.split_at(bytes.len() - 32);
    if Sha256::digest(body).as_slice() != trailer {
        return Err(invalid());
    }
    let mut records = Vec::new();
    let mut at = INDEX_MAGIC.len();
    while at < body.len() {
        if body.len() - at < 15 {
            return Err(invalid());
        }
        let kind = body[at];
        let path_length = u16::from_le_bytes([body[at + 1], body[at + 2]]) as usize;
        let offset = u64::from_le_bytes(body[at + 3..at + 11].try_into().unwrap());
        let length = u32::from_le_bytes(body[at + 11..at + 15].try_into().unwrap());
        at += 15;
        let path = body
            .get(at..at + path_length)
            .and_then(|p| std::str::from_utf8(p).ok())
            .ok_or_else(invalid)?;
        at += path_length;
        records.push(Loaded {
            kind,
            path: path.to_owned(),
            offset,
            length,
        });
    }
    Ok(records)
}
/// Read headers up to the first torn or invalid record.
fn scan(path: &Path, size: u64) -> std::io::Result<Vec<Loaded>> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    if file.read_exact(&mut magic).is_err() || &magic != SEGMENT_MAGIC {
        return Ok(Vec::new());
    }
    let mut at = SEGMENT_MAGIC.len() as u64;
    let mut records = Vec::new();
    loop {
        let mut fixed = [0u8; HEADER_FIXED];
        if file.read_exact(&mut fixed).is_err() || &fixed[..4] != RECORD_MAGIC {
            break;
        }
        let kind = fixed[4];
        let path_length = u16::from_le_bytes([fixed[5], fixed[6]]) as usize;
        let length = u32::from_le_bytes(fixed[7..11].try_into().unwrap());
        let mut rest = vec![0u8; path_length + CHECKSUM];
        if file.read_exact(&mut rest).is_err() {
            break;
        }
        let Ok(path) = std::str::from_utf8(&rest[..path_length]) else {
            break;
        };
        let expected = header(kind, path, length);
        let offset = at + expected.len() as u64;
        if expected[HEADER_FIXED..] != rest[..]
            || !(kind == KIND_CHUNK && length > 0 || kind == KIND_TOMBSTONE && length == 0)
            || offset + length as u64 > size
        {
            break;
        }
        records.push(Loaded {
            kind,
            path: path.to_owned(),
            offset,
            length,
        });
        file.seek_relative(length as i64)?;
        at = offset + length as u64;
    }
    Ok(records)
}

enum Job {
    Put {
        path: String,
        bytes: Vec<u8>,
        /// Replace a live record whose bytes failed verification.
        replace: bool,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Delete {
        path: String,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    #[cfg(test)]
    Compact(tokio::sync::oneshot::Sender<Result<()>>),
}

pub(crate) struct Shared {
    directory: PathBuf,
    index: RwLock<Index>,
    writer: Mutex<Option<mpsc::Sender<Job>>>,
}
impl Shared {
    fn load(directory: PathBuf) -> Result<Self> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&directory).map_err(io)? {
            let name = entry.map_err(io)?.file_name();
            if let Some(name) = name.to_str().filter(|n| n.ends_with(".seg")) {
                names.push(name.to_owned());
            }
        }
        names.sort();
        let mut index = Index::default();
        for (id, name) in names.into_iter().enumerate() {
            let path = directory.join(&name);
            let size = fs::metadata(&path).map_err(io)?.len();
            let (records, sealed) = match read_index(&path.with_extension("idx")) {
                Ok(records) => (records, true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    (scan(&path, size).map_err(io)?, false)
                }
                // A damaged index is rebuilt from the segment itself.
                Err(_) => (scan(&path, size).map_err(io)?, false),
            };
            let sequence: u64 = name
                .split('-')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or(Error(ErrorCode::IntegrityFailure))?;
            index.next_sequence = index.next_sequence.max(sequence + 1);
            for r in records {
                let segment = id as u32;
                index.load(
                    &r.path,
                    if r.kind == KIND_TOMBSTONE {
                        Location::Tombstone { segment }
                    } else {
                        Location::Live {
                            segment,
                            offset: r.offset,
                            length: r.length,
                        }
                    },
                );
            }
            index.segments.push(Some(SegmentInfo {
                name,
                size,
                live: 0,
                sealed,
            }));
        }
        index.count_live();
        Ok(Self {
            directory,
            index: RwLock::new(index),
            writer: Mutex::new(None),
        })
    }
    pub(crate) fn lookup(&self, path: &str) -> Option<Location> {
        self.index.read().unwrap().entries.get(path).copied()
    }
    fn segment_path(&self, segment: u32) -> Option<PathBuf> {
        let index = self.index.read().unwrap();
        let info = index.segments.get(segment as usize)?.as_ref()?;
        Some(self.directory.join(&info.name))
    }
    /// `None` when the path has no live record here.
    pub(crate) async fn read(&self, path: &str) -> Result<Option<Reader>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        // Compaction may remove a segment between lookup and open: look again once.
        for _ in 0..2 {
            let Some(Location::Live {
                segment,
                offset,
                length,
            }) = self.lookup(path)
            else {
                return Ok(None);
            };
            let Some(file) = self.segment_path(segment) else {
                continue;
            };
            let mut file = match tokio::fs::File::open(file).await {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io(e)),
            };
            file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
            return Ok(Some(Box::pin(file.take(length as u64))));
        }
        Err(Error(ErrorCode::DestinationUnavailable))
    }
    fn sender(self: &Arc<Self>) -> Result<mpsc::Sender<Job>> {
        let mut writer = self.writer.lock().unwrap();
        if let Some(sender) = writer.as_ref() {
            return Ok(sender.clone());
        }
        let (sender, receiver) = mpsc::channel();
        let shared = self.clone();
        std::thread::Builder::new()
            .name("sct-segments".into())
            .spawn(move || {
                Writer {
                    shared,
                    current: None,
                    recovered: false,
                }
                .run(receiver)
            })
            .map_err(unavailable)?;
        *writer = Some(sender.clone());
        Ok(sender)
    }
    async fn submit(
        self: &Arc<Self>,
        job: impl FnOnce(tokio::sync::oneshot::Sender<Result<()>>) -> Job,
    ) -> Result<()> {
        let (reply, response) = tokio::sync::oneshot::channel();
        if self.sender()?.send(job(reply)).is_err() {
            *self.writer.lock().unwrap() = None;
            return Err(Error(ErrorCode::DestinationUnavailable));
        }
        response.await.map_err(unavailable)?
    }
    pub(crate) async fn put(
        self: &Arc<Self>,
        path: String,
        bytes: Vec<u8>,
        replace: bool,
    ) -> Result<()> {
        self.submit(|reply| Job::Put {
            path,
            bytes,
            replace,
            reply,
        })
        .await
    }
    pub(crate) async fn delete(self: &Arc<Self>, path: String) -> Result<()> {
        self.submit(|reply| Job::Delete { path, reply }).await
    }
    #[cfg(test)]
    pub(crate) async fn compact(self: &Arc<Self>) -> Result<()> {
        self.submit(Job::Compact).await
    }
}

struct Current {
    segment: u32,
    file: File,
}
struct Writer {
    shared: Arc<Shared>,
    current: Option<Current>,
    /// Segments found unsealed at load (an earlier process stopped) get indexes.
    recovered: bool,
}
type Reply = tokio::sync::oneshot::Sender<Result<()>>;
impl Writer {
    fn run(mut self, receiver: mpsc::Receiver<Job>) {
        loop {
            let first = match receiver.recv_timeout(IDLE) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Compact while idle; a failed step waits for the next write.
                    if matches!(self.compact_step(), Ok(true)) {
                        continue;
                    }
                    match receiver.recv() {
                        Ok(job) => job,
                        Err(_) => return,
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            let mut jobs = vec![first];
            let mut bytes = 0;
            while jobs.len() < BATCH_JOBS && bytes < BATCH_BYTES {
                match receiver.try_recv() {
                    Ok(job) => {
                        if let Job::Put { bytes: b, .. } = &job {
                            bytes += b.len();
                        }
                        jobs.push(job)
                    }
                    Err(_) => break,
                }
            }
            self.batch(jobs);
        }
    }
    fn open(&mut self) -> Result<u32> {
        if let Some(current) = &self.current {
            return Ok(current.segment);
        }
        let directory = &self.shared.directory;
        if !directory.exists() {
            fs::create_dir_all(directory).map_err(io)?;
            sync_directory(directory.parent().ok_or(Error(ErrorCode::InternalError))?)?;
        }
        if !self.recovered {
            let unsealed: Vec<u32> = {
                let index = self.shared.index.read().unwrap();
                (0..index.segments.len() as u32)
                    .filter(|id| {
                        index.segments[*id as usize]
                            .as_ref()
                            .is_some_and(|s| !s.sealed)
                    })
                    .collect()
            };
            for segment in unsealed {
                self.seal(segment)?;
            }
            self.recovered = true;
        }
        let (segment, name) = {
            let mut index = self.shared.index.write().unwrap();
            let name = format!(
                "{:012}-{}.seg",
                index.next_sequence,
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            );
            index.next_sequence += 1;
            (index.segments.len() as u32, name)
        };
        let path = directory.join(&name);
        let mut file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(io)?;
        file.write_all(SEGMENT_MAGIC).map_err(io)?;
        file.sync_all().map_err(io)?;
        sync_directory(directory)?;
        self.shared
            .index
            .write()
            .unwrap()
            .segments
            .push(Some(SegmentInfo {
                name,
                size: SEGMENT_MAGIC.len() as u64,
                live: 0,
                sealed: false,
            }));
        self.current = Some(Current { segment, file });
        Ok(segment)
    }
    /// Append encoded records, sync, then publish them to the index.
    fn append(&mut self, records: Vec<(String, u8, Vec<u8>)>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let segment = self.open()?;
        let base = self.shared.index.read().unwrap().segments[segment as usize]
            .as_ref()
            .map(|s| s.size)
            .ok_or(Error(ErrorCode::InternalError))?;
        let mut buffer = Vec::new();
        let mut placed = Vec::with_capacity(records.len());
        for (path, kind, data) in records {
            buffer.extend_from_slice(&header(kind, &path, data.len() as u32));
            let location = if kind == KIND_TOMBSTONE {
                Location::Tombstone { segment }
            } else {
                Location::Live {
                    segment,
                    offset: base + buffer.len() as u64,
                    length: data.len() as u32,
                }
            };
            buffer.extend_from_slice(&data);
            placed.push((path, location));
        }
        let current = self.current.as_mut().expect("segment is open");
        let written = current
            .file
            .write_all(&buffer)
            .and_then(|()| current.file.sync_data());
        if let Err(e) = written {
            // The tail is unknown: never append to this segment again. It is
            // indexed from the catalog of acknowledged records at next load.
            self.current = None;
            self.recovered = false;
            self.shared.index.write().unwrap().segment(segment).sealed = false;
            return Err(io(e));
        }
        let full = {
            let mut index = self.shared.index.write().unwrap();
            for (path, location) in placed {
                index.apply(&path, location);
            }
            let info = index.segment(segment);
            info.size += buffer.len() as u64;
            info.size >= SEGMENT_TARGET
        };
        if full {
            self.current = None;
            self.seal(segment)?;
        }
        Ok(())
    }
    fn batch(&mut self, jobs: Vec<Job>) {
        let mut records = Vec::new();
        let mut replies: Vec<Reply> = Vec::new();
        // Paths already planned in this batch, with whether they end deleted.
        let mut planned: HashMap<String, bool> = HashMap::new();
        for job in jobs {
            match job {
                Job::Put {
                    path,
                    bytes,
                    replace,
                    reply,
                } => {
                    let existing = match planned.get(&path) {
                        Some(true) => Some(Location::Tombstone { segment: 0 }),
                        Some(false) => {
                            replies.push(reply);
                            continue;
                        }
                        None => self.shared.lookup(&path),
                    };
                    match existing {
                        Some(Location::Tombstone { .. }) => {
                            let _ = reply.send(Err(Error(ErrorCode::IntegrityFailure)));
                        }
                        Some(Location::Live { .. }) if !replace => {
                            let _ = reply.send(Ok(()));
                        }
                        _ => {
                            planned.insert(path.clone(), false);
                            records.push((path, KIND_CHUNK, bytes));
                            replies.push(reply);
                        }
                    }
                }
                Job::Delete { path, reply } => {
                    let deleted = planned.get(&path).copied().unwrap_or_else(|| {
                        matches!(self.shared.lookup(&path), Some(Location::Tombstone { .. }))
                    });
                    if !deleted {
                        planned.insert(path.clone(), true);
                        records.push((path, KIND_TOMBSTONE, Vec::new()));
                    }
                    replies.push(reply);
                }
                #[cfg(test)]
                Job::Compact(reply) => {
                    let result = (|| {
                        while self.compact_step()? {}
                        Ok(())
                    })();
                    let _ = reply.send(result);
                }
            }
        }
        let result = self.append(records).map_err(|e| e.0);
        for reply in replies {
            let _ = reply.send(result.clone().map_err(Error));
        }
    }
    /// Write `<segment>.idx` from the entries the index points at in it.
    fn seal(&self, segment: u32) -> Result<()> {
        let (name, mut body) = {
            let index = self.shared.index.read().unwrap();
            let info = index.segments[segment as usize]
                .as_ref()
                .ok_or(Error(ErrorCode::InternalError))?;
            let mut body = INDEX_MAGIC.to_vec();
            for (path, location) in &index.entries {
                let (kind, offset, length) = match *location {
                    Location::Live {
                        segment: s,
                        offset,
                        length,
                    } if s == segment => (KIND_CHUNK, offset, length),
                    Location::Tombstone { segment: s } if s == segment => (KIND_TOMBSTONE, 0, 0),
                    _ => continue,
                };
                body.push(kind);
                body.extend_from_slice(&(path.len() as u16).to_le_bytes());
                body.extend_from_slice(&offset.to_le_bytes());
                body.extend_from_slice(&length.to_le_bytes());
                body.extend_from_slice(path.as_bytes());
            }
            (info.name.clone(), body)
        };
        let trailer = Sha256::digest(&body);
        body.extend_from_slice(&trailer);
        let target = self.shared.directory.join(name).with_extension("idx");
        let temporary = target.with_extension("idx.tmp");
        let mut file = File::create(&temporary).map_err(io)?;
        file.write_all(&body).map_err(io)?;
        file.sync_all().map_err(io)?;
        fs::rename(&temporary, &target).map_err(io)?;
        sync_directory(&self.shared.directory)?;
        self.shared.index.write().unwrap().segment(segment).sealed = true;
        Ok(())
    }
    /// Move up to one batch out of the most dead sealed segment. Returns whether
    /// there was work.
    fn compact_step(&mut self) -> Result<bool> {
        let current = self.current.as_ref().map(|c| c.segment);
        let candidate = {
            let index = self.shared.index.read().unwrap();
            index
                .segments
                .iter()
                .enumerate()
                .filter_map(|(id, s)| Some((id as u32, s.as_ref()?)))
                .filter(|(id, s)| {
                    s.sealed
                        && Some(*id) != current
                        && s.size.saturating_sub(s.live) * 10 >= s.size * 3
                })
                .max_by_key(|(_, s)| s.size.saturating_sub(s.live))
                .map(|(id, _)| id)
        };
        let Some(segment) = candidate else {
            return Ok(false);
        };
        let source = self
            .shared
            .segment_path(segment)
            .ok_or(Error(ErrorCode::InternalError))?;
        let moving: Vec<(String, Location)> = {
            let index = self.shared.index.read().unwrap();
            let mut moving = Vec::new();
            let mut bytes = 0;
            for (path, location) in &index.entries {
                if location.segment() == segment {
                    moving.push((path.to_string(), *location));
                    bytes += weight(path, *location) as usize;
                    if bytes >= BATCH_BYTES {
                        break;
                    }
                }
            }
            moving
        };
        if moving.is_empty() {
            let name = {
                let mut index = self.shared.index.write().unwrap();
                let info = index.segments[segment as usize]
                    .take()
                    .ok_or(Error(ErrorCode::InternalError))?;
                info.name
            };
            let path = self.shared.directory.join(name);
            for file in [path.with_extension("idx"), path] {
                match fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io(e)),
                }
            }
            sync_directory(&self.shared.directory)?;
            return Ok(true);
        }
        let mut file = File::open(&source).map_err(io)?;
        let mut records = Vec::with_capacity(moving.len());
        for (path, location) in moving {
            match location {
                Location::Live { offset, length, .. } => {
                    let mut data = vec![0u8; length as usize];
                    file.seek(SeekFrom::Start(offset)).map_err(io)?;
                    file.read_exact(&mut data).map_err(io)?;
                    records.push((path, KIND_CHUNK, data));
                }
                Location::Tombstone { .. } => records.push((path, KIND_TOMBSTONE, Vec::new())),
            }
        }
        self.append(records)?;
        Ok(true)
    }
}

/// Every store of a process that opens one directory shares its index and
/// writer, so a store reopened by reconfiguration sees the same deletes.
static OPEN: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::sync::Weak<Shared>>>> =
    std::sync::LazyLock::new(Default::default);

/// The segment directory of one local destination, loaded on first use.
pub(crate) struct Segments {
    directory: PathBuf,
    /// Whether this store may create the directory (`layout = "segments"`).
    create: bool,
    /// Tests stand for separate processes by not sharing.
    shared_in_process: bool,
    shared: tokio::sync::OnceCell<Option<Arc<Shared>>>,
}
impl Segments {
    pub(crate) fn new(objects: &Path, create: bool) -> Self {
        Self {
            directory: objects.join("segments"),
            create,
            shared_in_process: true,
            shared: tokio::sync::OnceCell::new(),
        }
    }
    #[cfg(test)]
    pub(crate) fn separate_process(objects: &Path, create: bool) -> Self {
        Self {
            shared_in_process: false,
            ..Self::new(objects, create)
        }
    }
    /// `None` when the destination has no segments and may not create them.
    pub(crate) async fn shared(&self) -> Result<Option<Arc<Shared>>> {
        self.shared
            .get_or_try_init(|| async {
                let directory = self.directory.clone();
                let create = self.create;
                let share = self.shared_in_process;
                tokio::task::spawn_blocking(move || {
                    let mut open = OPEN.lock().unwrap();
                    if share && let Some(shared) = open.get(&directory).and_then(|w| w.upgrade()) {
                        return Ok(Some(shared));
                    }
                    let shared = Self::load(directory.clone(), create)?;
                    if share && let Some(shared) = &shared {
                        open.insert(directory, Arc::downgrade(shared));
                    }
                    Ok(shared)
                })
                .await
                .map_err(unavailable)?
            })
            .await
            .cloned()
    }
    fn load(directory: PathBuf, create: bool) -> Result<Option<Arc<Shared>>> {
        match fs::metadata(&directory) {
            Ok(_) => Shared::load(directory).map(|s| Some(Arc::new(s))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                Ok(Some(Arc::new(Shared {
                    directory,
                    index: RwLock::new(Index::default()),
                    writer: Mutex::new(None),
                })))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        local_store::{Layout, LocalStore},
        payload::{DeleteOutcome, ObjectKey, ObjectStore, reader, tests::key, verified},
    };
    use std::path::{Path, PathBuf};

    fn directory() -> PathBuf {
        let d = std::env::temp_dir().join(format!("sct-segments-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&d).unwrap();
        d
    }
    /// A store as a new process would open it.
    fn segments(d: &Path) -> LocalStore {
        let mut store = LocalStore::with_layout(d, 0, Layout::Segments).unwrap();
        store.segments = super::Segments::separate_process(&d.canonicalize().unwrap(), true);
        store
    }
    fn payload(n: usize, size: usize) -> Vec<u8> {
        (0..size).map(|i| (i * 31 + n * 7) as u8).collect()
    }
    async fn put(store: &LocalStore, bytes: &[u8], generation: &str) -> ObjectKey {
        let k = key(bytes, generation);
        store
            .put(&k, bytes.len() as u64, reader(bytes.to_vec()))
            .await
            .unwrap();
        k
    }
    async fn read(store: &LocalStore, k: &ObjectKey, length: usize) -> Vec<u8> {
        verified(store.read(k).await.unwrap(), k, length as u64)
            .await
            .unwrap()
    }
    fn files(d: &Path, extension: &str) -> Vec<PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(d.join("segments"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == extension))
            .collect();
        found.sort();
        found
    }

    #[tokio::test]
    async fn segments_meet_store_conformance_without_object_files() {
        let d = directory();
        let store = segments(&d);
        crate::payload::tests::conformance(&store).await;
        let entries: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("segments")]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn reopening_finds_objects_and_tombstones_with_and_without_indexes() {
        let d = directory();
        let first = segments(&d);
        let kept = put(&first, &payload(1, 3000), "kept").await;
        let gone = put(&first, &payload(2, 3000), "gone").await;
        first.delete(&gone).await.unwrap();
        // Unsealed: the next process scans headers.
        let second = segments(&d);
        assert_eq!(read(&second, &kept, 3000).await, payload(1, 3000));
        assert_eq!(second.stat(&gone).await.unwrap(), None);
        assert!(second.read(&gone).await.is_err());
        assert!(
            second
                .put(&gone, 3000, reader(payload(2, 3000)))
                .await
                .is_err()
        );
        // The first write of a later process seals the earlier segment.
        put(&second, &payload(3, 3000), "other").await;
        assert_eq!(files(&d, "idx").len(), 1);
        let third = segments(&d);
        assert_eq!(read(&third, &kept, 3000).await, payload(1, 3000));
        assert!(
            third
                .put(&gone, 3000, reader(payload(2, 3000)))
                .await
                .is_err()
        );
        // A damaged index falls back to scanning the segment.
        std::fs::write(&files(&d, "idx")[0], b"garbage").unwrap();
        let fourth = segments(&d);
        assert_eq!(read(&fourth, &kept, 3000).await, payload(1, 3000));
        assert_eq!(fourth.stat(&gone).await.unwrap(), None);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn a_torn_tail_is_ignored_and_a_torn_record_is_replaced() {
        let d = directory();
        let first = segments(&d);
        let intact = put(&first, &payload(1, 5000), "intact").await;
        let torn = put(&first, &payload(2, 5000), "torn").await;
        let segment = files(&d, "seg")[0].clone();
        // Damage the last record's data, as an unacknowledged batch could be,
        // then add half a header.
        let mut bytes = std::fs::read(&segment).unwrap();
        let end = bytes.len();
        bytes[end - 10] ^= 0xff;
        bytes.extend_from_slice(b"SCTR\x01\x05");
        std::fs::write(&segment, &bytes).unwrap();
        let second = segments(&d);
        assert_eq!(read(&second, &intact, 5000).await, payload(1, 5000));
        assert!(
            verified(second.read(&torn).await.unwrap(), &torn, 5000)
                .await
                .is_err()
        );
        // Retrying the write replaces the damaged record.
        put(&second, &payload(2, 5000), "torn").await;
        assert_eq!(read(&second, &torn, 5000).await, payload(2, 5000));
        let third = segments(&d);
        assert_eq!(read(&third, &torn, 5000).await, payload(2, 5000));
        assert_eq!(read(&third, &intact, 5000).await, payload(1, 5000));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn file_objects_stay_readable_and_deletable_beside_segments() {
        let d = directory();
        let old = LocalStore::new(&d, 0).unwrap();
        let file = put(&old, &payload(1, 2000), "file").await;
        let store = segments(&d);
        assert_eq!(store.stat(&file).await.unwrap(), Some(2000));
        assert_eq!(read(&store, &file, 2000).await, payload(1, 2000));
        put(&store, &payload(1, 2000), "file").await;
        let new = put(&store, &payload(2, 2000), "new").await;
        assert!(!d.join(new.path()).exists());
        assert_eq!(store.delete(&file).await.unwrap(), DeleteOutcome::Confirmed);
        assert_eq!(store.stat(&file).await.unwrap(), None);
        assert!(
            store
                .put(&file, 2000, reader(payload(1, 2000)))
                .await
                .is_err()
        );
        // A store configured for files still serves an existing segment directory.
        let files_layout = LocalStore::new(&d, 0).unwrap();
        assert_eq!(read(&files_layout, &new, 2000).await, payload(2, 2000));
        assert_eq!(files_layout.stat(&file).await.unwrap(), None);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn concurrent_writes_share_batches_and_all_land() {
        let d = directory();
        let store = std::sync::Arc::new(segments(&d));
        let mut tasks = tokio::task::JoinSet::new();
        for n in 0..32 {
            let store = store.clone();
            tasks.spawn(async move { put(&store, &payload(n, 70_000), &format!("g{n}")).await });
        }
        let keys = tasks.join_all().await;
        let reopened = segments(&d);
        for (n, k) in keys.iter().enumerate() {
            let expected = payload(k.generation.as_str()[1..].parse().unwrap(), 70_000);
            assert_eq!(read(&reopened, k, 70_000).await, expected, "object {n}");
        }
        assert_eq!(files(&d, "seg").len(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn compaction_keeps_live_objects_and_tombstones_and_frees_the_segment() {
        let d = directory();
        let first = segments(&d);
        let mut keys = Vec::new();
        for n in 0..10 {
            keys.push(put(&first, &payload(n, 50_000), &format!("g{n}")).await);
        }
        let old = files(&d, "seg")[0].clone();
        // A second process seals the first segment, then most of it dies.
        let second = segments(&d);
        for k in &keys[..7] {
            second.delete(k).await.unwrap();
        }
        let shared = second.segments.shared().await.unwrap().unwrap();
        shared.compact().await.unwrap();
        assert!(!old.exists());
        assert!(!old.with_extension("idx").exists());
        for (n, k) in keys.iter().enumerate().skip(7) {
            assert_eq!(read(&second, k, 50_000).await, payload(n, 50_000));
        }
        let third = segments(&d);
        for (n, k) in keys.iter().enumerate() {
            if n < 7 {
                assert_eq!(third.stat(k).await.unwrap(), None);
                assert!(
                    third
                        .put(k, 50_000, reader(payload(n, 50_000)))
                        .await
                        .is_err()
                );
            } else {
                assert_eq!(read(&third, k, 50_000).await, payload(n, 50_000));
            }
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn stores_of_one_process_share_deletes() {
        let d = directory();
        let first = LocalStore::with_layout(&d, 0, Layout::Segments).unwrap();
        let k = put(&first, &payload(1, 1000), "g").await;
        let reconfigured = LocalStore::with_layout(&d, 0, Layout::Segments).unwrap();
        reconfigured.delete(&k).await.unwrap();
        assert_eq!(first.stat(&k).await.unwrap(), None);
        assert!(first.put(&k, 1000, reader(payload(1, 1000))).await.is_err());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn opening_writes_nothing() {
        let d = directory();
        let store = segments(&d);
        assert_eq!(store.stat(&key(b"x", "g")).await.unwrap(), None);
        assert!(store.read(&key(b"x", "g")).await.is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        std::fs::remove_dir_all(d).unwrap();
    }
}
