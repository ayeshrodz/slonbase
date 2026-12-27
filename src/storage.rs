//! File storage. Keys look like `{collectionId}/{recordId}/{filename}` and are stored on
//! the local filesystem or in an S3 bucket (chosen in the settings).

use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::Stream;
use tokio::io::AsyncWriteExt;

use crate::s3;

pub type ByteStream = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

/// A stored file opened for reading.
pub struct Object {
    /// The length of what the stream gives, when the storage said (an S3 server may answer
    /// without a `Content-Length`).
    pub size: Option<u64>,
    pub stream: ByteStream,
}

pub enum Storage {
    Local(Local),
    S3(Box<s3::Client>),
    /// Misconfigured storage: every operation fails with this message (rather than
    /// silently writing somewhere else).
    Unavailable(String),
}

/// Each part of a key must be a plain name: no separators, no `..`, no hidden files.
fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 255
        && !part.starts_with('.')
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// The id of the next local storage made (see [`Local::changes`]).
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn check_key(key: &str) -> Result<()> {
    anyhow::ensure!(
        key.split('/').all(valid_part),
        "invalid storage key {key:?}"
    );
    Ok(())
}

impl Storage {
    pub fn local(root: impl Into<PathBuf>) -> Self {
        Self::Local(Local {
            root: root.into(),
            // (each storage has an id of its own, so a figure measured under an earlier one,
            // when the settings replaced it, is never taken for current)
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            changes: Default::default(),
            writes: Default::default(),
            #[cfg(test)]
            running: Arc::new(tokio::sync::watch::channel(0).0),
            #[cfg(test)]
            write_wait: Default::default(),
        })
    }

    /// For tests: how long a delete waits for a write under way (the usual wait is short).
    #[cfg(test)]
    pub(crate) fn set_write_wait(&self, wait: std::time::Duration) {
        if let Self::Local(local) = self {
            *local.write_wait.lock().expect("wait lock") = Some(wait);
        }
    }

    /// For tests: waits, `bound` at most, until every write started so far has ended (its file
    /// stored or removed, its temporary file gone). False when one is still going by then.
    #[cfg(test)]
    pub(crate) async fn writes_ended(&self, bound: std::time::Duration) -> bool {
        let Self::Local(local) = self else {
            return true;
        };
        let mut running = local.running.subscribe();
        tokio::time::timeout(bound, running.wait_for(|n| *n == 0))
            .await
            .is_ok()
    }

    pub fn s3(config: s3::Config) -> Self {
        match s3::Client::new(config) {
            Ok(client) => Self::S3(Box::new(client)),
            Err(err) => Self::Unavailable(format!("{err:#}")),
        }
    }

    fn unavailable(message: &str) -> anyhow::Error {
        anyhow::anyhow!("the file storage is unavailable: {message}")
    }

    /// A short description for logs.
    pub fn describe(&self) -> String {
        match self {
            Self::Local(local) => format!("local directory {}", local.root.display()),
            Self::S3(client) => format!(
                "S3 bucket {} at {}",
                client.config().bucket,
                client.config().endpoint
            ),
            Self::Unavailable(message) => format!("unavailable ({message})"),
        }
    }

    /// Whether `other` keeps its files in the same place: the same directory, or the same bucket
    /// at the same endpoint. The settings make a new storage for any change of the S3 settings
    /// (credentials, `presignedDownloads`...), which may still name the same files.
    pub fn same_place(&self, other: &Storage) -> bool {
        let endpoint = |e: &str| e.trim_end_matches('/').to_ascii_lowercase();
        match (self, other) {
            (Self::Local(a), Self::Local(b)) => a.root == b.root,
            (Self::S3(a), Self::S3(b)) => {
                let (a, b) = (a.config(), b.config());
                a.bucket == b.bucket && endpoint(&a.endpoint) == endpoint(&b.endpoint)
            }
            _ => false,
        }
    }

    /// The S3 client, when files are in S3.
    pub fn s3_client(&self) -> Option<&s3::Client> {
        match self {
            Self::S3(client) => Some(client),
            _ => None,
        }
    }

    /// Writes a file (atomically on the local filesystem).
    pub async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        check_key(key)?;
        match self {
            Self::Local(local) => {
                // (the revision for the usage figures moves in the write's own task, which ends
                // whether the caller waits for it or not)
                local.put(key, data).await
            }
            Self::S3(client) => client.put(key, data).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    pub async fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        check_key(key)?;
        match self {
            Self::Local(local) => match tokio::fs::read(local.path(key)).await {
                Ok(data) => Ok(Some(data)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            _ => {
                use futures_util::TryStreamExt;
                let Some(object) = self.open(key).await? else {
                    return Ok(None);
                };
                let mut data = Vec::with_capacity(object.size.unwrap_or_default() as usize);
                let mut stream = object.stream;
                while let Some(chunk) = stream.try_next().await? {
                    data.extend_from_slice(&chunk);
                }
                Ok(Some(data))
            }
        }
    }

    /// Opens a file for streaming, with its size.
    pub async fn open(&self, key: &str) -> Result<Option<Object>> {
        check_key(key)?;
        match self {
            Self::Local(local) => match tokio::fs::File::open(local.path(key)).await {
                Ok(file) => {
                    let size = file.metadata().await?.len();
                    Ok(Some(Object {
                        size: Some(size),
                        stream: Box::pin(file_chunks(file)),
                    }))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::S3(client) => client.open(key).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// The size of a file, or `None` when it doesn't exist.
    pub async fn size(&self, key: &str) -> Result<Option<u64>> {
        check_key(key)?;
        match self {
            Self::Local(local) => match tokio::fs::metadata(local.path(key)).await {
                Ok(meta) => Ok(Some(meta.len())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::S3(client) => client.size(key).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// Opens bytes `start..=end` of a file (`size` is the length of that range).
    pub async fn open_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Object>> {
        check_key(key)?;
        anyhow::ensure!(start <= end, "invalid range");
        let len = end - start + 1;
        match self {
            Self::Local(local) => match tokio::fs::File::open(local.path(key)).await {
                Ok(mut file) => {
                    use tokio::io::{AsyncReadExt, AsyncSeekExt};
                    file.seek(std::io::SeekFrom::Start(start)).await?;
                    Ok(Some(Object {
                        size: Some(len),
                        stream: Box::pin(file_chunks(file.take(len))),
                    }))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::S3(client) => client.open_range(key, start, end).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    pub async fn exists(&self, key: &str) -> Result<bool> {
        check_key(key)?;
        match self {
            Self::Local(local) => Ok(tokio::fs::try_exists(local.path(key)).await?),
            Self::S3(client) => client.exists(key).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        match self {
            Self::Local(local) => {
                #[cfg(test)]
                pause_matching(&format!("delete:{key}")).await;
                // (a write that is still under way ends first, or it would store the file after)
                local.finish_write(key).await;
                let result = tokio::fs::remove_file(local.path(key)).await;
                local.changed();
                match result {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                }
            }
            Self::S3(client) => client.delete(key).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// Deletes every file under a directory key (e.g. a record's or a collection's files).
    pub async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        check_key(prefix)?;
        match self {
            Self::Local(local) => {
                let result = tokio::fs::remove_dir_all(local.path(prefix)).await;
                local.changed();
                match result {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                }
            }
            Self::S3(client) => {
                let keys = client.list(&format!("{prefix}/")).await?;
                client.delete_many(&keys).await
            }
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// [`Storage::delete_prefix`], except the files whose keys are in `keep`: a record deleted and
    /// created again with the same id in one transaction keeps the files of the new one. On the
    /// local filesystem, a write still under way (its temporary file) is left to end as it
    /// does, and the directory goes only if nothing is left in it.
    pub async fn delete_prefix_except(&self, prefix: &str, keep: &[&str]) -> Result<()> {
        check_key(prefix)?;
        match self {
            Self::Local(local) => {
                let result: std::io::Result<()> = async {
                    let mut entries = tokio::fs::read_dir(local.path(prefix)).await?;
                    while let Some(entry) = entries.next_entry().await? {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let key = format!("{prefix}/{name}");
                        // (a file stored before its write takes the record's lock: that write
                        // looks for it under the lock, and stores it again if it isn't there)
                        if keep.contains(&key.as_str()) || name.starts_with(".tmp-") {
                            continue;
                        }
                        if entry.file_type().await?.is_dir() {
                            tokio::fs::remove_dir_all(entry.path()).await?;
                        } else {
                            tokio::fs::remove_file(entry.path()).await?;
                        }
                    }
                    // (fails while something is left in it)
                    let _ = tokio::fs::remove_dir(local.path(prefix)).await;
                    Ok(())
                }
                .await;
                local.changed();
                match result {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                }
            }
            Self::S3(client) => {
                let keys: Vec<String> = client
                    .list(&format!("{prefix}/"))
                    .await?
                    .into_iter()
                    .filter(|k| !keep.contains(&k.as_str()))
                    .collect();
                client.delete_many(&keys).await
            }
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// Stores a file from disk (moved when the storage is local, streamed to S3).
    pub async fn put_file(&self, key: &str, path: &Path) -> Result<()> {
        check_key(key)?;
        match self {
            Self::Local(local) => {
                // (counted when it starts and again when it ends, however it ends: a figure
                // measured meanwhile may have counted a partly written file)
                local.changed();
                let result = async {
                    let target = local.path(key);
                    if let Some(dir) = target.parent() {
                        tokio::fs::create_dir_all(dir).await?;
                    }
                    // on disk before it has its name: after a power loss a stored file must not
                    // be empty or cut short
                    sync_file(path).await?;
                    if tokio::fs::rename(path, &target).await.is_err() {
                        // another file system: copy, then remove the source
                        copy_into_place(path, &target).await?;
                        let _ = tokio::fs::remove_file(path).await;
                    }
                    if let Some(dir) = target.parent() {
                        sync_dir(dir).await;
                    }
                    Ok(())
                }
                .await;
                local.changed();
                result
            }
            Self::S3(client) => client.put_file(key, path).await,
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// The files directly under the root (local) or in the bucket's root (S3), with their
    /// size and modification time (`YYYY-MM-DD HH:MM:SS.sssZ`).
    pub async fn list_root(&self) -> Result<Vec<(String, u64, String)>> {
        match self {
            Self::Local(local) => {
                let mut out = Vec::new();
                let mut entries = match tokio::fs::read_dir(&local.root).await {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
                    Err(e) => return Err(e.into()),
                };
                while let Some(entry) = entries.next_entry().await? {
                    let name = entry.file_name().to_string_lossy().to_string();
                    // a file written under a temporary name and renamed (a backup being made)
                    // can be gone by now: it isn't listed, and the listing doesn't fail
                    let meta = match entry.metadata().await {
                        Ok(meta) => meta,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    if !meta.is_file() || !valid_part(&name) {
                        continue;
                    }
                    let modified: chrono::DateTime<chrono::Utc> = meta.modified()?.into();
                    out.push((name, meta.len(), crate::datetime::format(&modified)));
                }
                Ok(out)
            }
            Self::S3(client) => Ok(client
                .list_objects("")
                .await?
                .into_iter()
                .filter(|o| !o.key.contains('/') && valid_part(&o.key))
                .map(|o| {
                    let modified = crate::datetime::parse(&o.modified)
                        .map(|d| crate::datetime::format(&d))
                        .unwrap_or(o.modified);
                    (o.key, o.size, modified)
                })
                .collect()),
            Self::Unavailable(message) => Err(Self::unavailable(message)),
        }
    }

    /// Checks that files can be written, read and deleted (`/api/settings/test/s3`).
    pub async fn check(&self) -> Result<()> {
        let key = format!("_slonbase_test_{}.txt", crate::ids::random_id(12));
        let content = b"slonbase storage test";
        self.put(&key, Bytes::from_static(content))
            .await
            .context("write failed")?;
        let read = self.read(&key).await.context("read failed");
        let deleted = self.delete(&key).await.context("delete failed");
        anyhow::ensure!(
            read?.as_deref() == Some(&content[..]),
            "the written file read back differently"
        );
        deleted
    }
}

pub struct Local {
    root: PathBuf,
    /// Counts the writes and deletes made through this storage, so that the settings page's
    /// usage figures know when they are out of date (see `storage_info`).
    changes: Arc<std::sync::atomic::AtomicU64>,
    id: u64,
    /// The writes under way, by key: a task that was started goes on when its caller is stopped,
    /// so a delete of the key waits for it (see [`Local::put`]).
    writes: Arc<std::sync::Mutex<Writes>>,
    /// How many write tasks are going (tests wait for none, see [`Storage::writes_ended`]).
    #[cfg(test)]
    running: Arc<tokio::sync::watch::Sender<usize>>,
    /// How long a delete of this storage waits for a write, when a test sets one (a test that
    /// checks a removal that is still waiting must not race the usual wait).
    #[cfg(test)]
    write_wait: std::sync::Mutex<Option<std::time::Duration>>,
}

/// The writes under way: by key, each with an id (several of a key can overlap).
#[derive(Default)]
struct Writes {
    next: u64,
    by_key: std::collections::HashMap<String, Vec<InFlight>>,
}

struct InFlight {
    id: u64,
    ended: tokio::sync::watch::Receiver<()>,
    /// Set by a delete that gave up waiting: the write removes its file when it is done.
    delete_when_done: bool,
    /// Set by the write when it has decided to publish its file (and is renaming it): a delete
    /// can't mark it any more, and waits for it to end.
    renaming: bool,
}

/// Counts a write task down when it ends, wherever it ends.
#[cfg(test)]
struct Counted(Arc<tokio::sync::watch::Sender<usize>>);

#[cfg(test)]
impl Drop for Counted {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Takes the write `id` of `key` out of the table; true when a delete that gave up waiting for it
/// had marked it. Does nothing (false) for a write that was taken out already.
fn leave(writes: &mut Writes, key: &str, id: u64) -> bool {
    let mut marked = false;
    if let Some(list) = writes.by_key.get_mut(key) {
        if let Some(at) = list.iter().position(|w| w.id == id) {
            marked = list.remove(at).delete_when_done;
        }
        if list.is_empty() {
            writes.by_key.remove(key);
        }
    }
    marked
}

/// The write `id` of `key` decides, under the lock of the writes: true when a delete that gave
/// up waiting marked it (it is taken out of the table, and the caller removes its temporary file);
/// false when it is to publish its file, and is noted as renaming, which a delete can no longer
/// mark but waits for. The lock is let go before the rename: it is only held for these lines.
fn begin_publish(writes: &mut Writes, key: &str, id: u64) -> bool {
    let marked = writes
        .by_key
        .get(key)
        .and_then(|list| list.iter().find(|w| w.id == id))
        .is_some_and(|w| w.delete_when_done);
    if marked {
        return leave(writes, key, id);
    }
    if let Some(write) = writes
        .by_key
        .get_mut(key)
        .and_then(|list| list.iter_mut().find(|w| w.id == id))
    {
        write.renaming = true;
    }
    false
}

/// How long a delete waits for a write of its key.
#[cfg(not(test))]
const WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const WRITE_WAIT: std::time::Duration = std::time::Duration::from_millis(600);

impl Local {
    fn path(&self, key: &str) -> PathBuf {
        // (the key is checked: the root, configured, may well contain `..`)
        debug_assert!(
            std::path::Path::new(key)
                .components()
                .all(|c| !matches!(c, Component::ParentDir))
        );
        let mut path = self.root.clone();
        path.extend(key.split('/'));
        path
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let path = self.path(key);
        // (a task of its own: a write that the caller stops, by a timeout, still ends, with the
        // file stored or none left, and no temporary file behind; a delete of the key waits for it)
        let (ended_by, ended) = tokio::sync::watch::channel(());
        let id = {
            let mut writes = self.writes.lock().expect("writes lock");
            writes.next += 1;
            let id = writes.next;
            writes
                .by_key
                .entry(key.to_string())
                .or_default()
                .push(InFlight {
                    id,
                    ended,
                    delete_when_done: false,
                    renaming: false,
                });
            id
        };
        let (writes, key) = (self.writes.clone(), key.to_string());
        let changes = self.changes.clone();
        #[cfg(test)]
        let running = {
            self.running.send_modify(|n| *n += 1);
            self.running.clone()
        };
        tokio::spawn(async move {
            #[cfg(test)]
            let _counted = Counted(running);
            let result = write_file(path, data, &writes, &key, id).await;
            // (the entry goes at the rename; this covers a write that failed before it)
            leave(&mut writes.lock().expect("writes lock"), &key, id);
            // (after the rename, or the removal of the temporary file of a write that gave way)
            changes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            drop(ended_by);
            result
        })
        .await
        .context("the write was interrupted")?
    }

    /// Waits (a few seconds at most) for the writes of `key` that are under way; one that is
    /// still going then removes its file when it is done.
    async fn finish_write(&self, key: &str) {
        let waiting: Vec<(u64, tokio::sync::watch::Receiver<()>)> = self
            .writes
            .lock()
            .expect("writes lock")
            .by_key
            .get(key)
            .map(|list| list.iter().map(|w| (w.id, w.ended.clone())).collect())
            .unwrap_or_default();
        // (one deadline for all of them: a delete waits `WRITE_WAIT` at most, not once per write)
        #[cfg(test)]
        let wait = self
            .write_wait
            .lock()
            .expect("wait lock")
            .unwrap_or(WRITE_WAIT);
        #[cfg(not(test))]
        let wait = WRITE_WAIT;
        let deadline = tokio::time::Instant::now() + wait;
        for (id, mut ended) in waiting {
            // (the sender is dropped when the write ends, which is an error here)
            if tokio::time::timeout_at(deadline, ended.changed())
                .await
                .is_err()
            {
                let renaming = {
                    let mut writes = self.writes.lock().expect("writes lock");
                    match writes
                        .by_key
                        .get_mut(key)
                        .and_then(|list| list.iter_mut().find(|w| w.id == id))
                    {
                        Some(write) if write.renaming => true,
                        Some(write) => {
                            write.delete_when_done = true;
                            false
                        }
                        None => false,
                    }
                };
                if renaming {
                    // (publishing its file, which a mark would come too late for: the rename is
                    // all that is left, and the file is removed once it is done)
                    let _ = ended.changed().await;
                }
            }
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn changed(&self) {
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Which storage this is and how many writes and deletes were made through it so far: two
    /// equal values mean nothing was written or deleted in between.
    pub fn changes(&self) -> (u64, u64) {
        (
            self.id,
            self.changes.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

/// Streams a file (or any reader) in 64 KiB chunks.
pub(crate) fn file_chunks<R: tokio::io::AsyncRead + Unpin + Send>(
    file: R,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    futures_util::stream::unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Bytes::from(buf)), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    })
}

/// Makes a file's data durable.
async fn sync_file(path: &Path) -> std::io::Result<()> {
    // (opened for writing: Windows doesn't flush a file opened only for reading)
    let file = tokio::fs::OpenOptions::new().write(true).open(path).await?;
    file.sync_all().await
}

/// Makes the names in a directory durable, where the system allows it (best effort).
async fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = tokio::fs::File::open(dir).await {
        let _ = dir.sync_all().await;
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Copies `source` to `target` through a temporary file beside it (hidden, so it is never
/// listed, and with a name of its own), synced before it takes the name.
async fn copy_into_place(source: &Path, target: &Path) -> Result<()> {
    let dir = target.parent().context("key has no directory")?;
    let tmp = dir.join(format!(".tmp-{}", crate::ids::random_id(12)));
    let result = async {
        tokio::fs::copy(source, &tmp).await?;
        sync_file(&tmp).await?;
        tokio::fs::rename(&tmp, target).await?;
        anyhow::Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// Writes `data` to `path` through a temporary file in its directory, renamed once it is synced.
///
/// Whether to rename is decided under the lock of the writes under way, which is let go before
/// any I/O (a slow filesystem must not hold up the writes and deletes of other keys, or the
/// runtime's workers): a write that a delete marked (it stopped waiting) removes its temporary
/// file and doesn't publish, so the file never appears; a write that isn't marked notes that it
/// is renaming, so a delete that comes meanwhile waits for it instead of marking it too late,
/// and then removes the file itself.
async fn write_file(
    path: PathBuf,
    data: Bytes,
    writes: &std::sync::Mutex<Writes>,
    key: &str,
    id: u64,
) -> Result<()> {
    let dir = path.parent().context("key has no directory")?;
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("failed to create {}", dir.display()))?;
    let tmp = dir.join(format!(".tmp-{}", crate::ids::random_id(12)));
    let result = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        file.write_all(&data).await?;
        file.sync_all().await?;
        #[cfg(test)]
        pause_for_tests(&path, id).await;
        // (decided under the lock, which is let go before the I/O: from here a delete can't mark
        // this write, it waits for it)
        let marked = begin_publish(&mut writes.lock().expect("writes lock"), key, id);
        if marked {
            tokio::fs::remove_file(&tmp).await?;
        } else {
            #[cfg(test)]
            pause_matching(&format!("rename:{}", path.display())).await;
            tokio::fs::rename(&tmp, &path).await?;
        }
        anyhow::Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

/// Tests hold a write whose path contains the name, before its rename, until a permit is added.
#[cfg(test)]
pub(crate) static PAUSES: std::sync::Mutex<Vec<Held>> = std::sync::Mutex::new(Vec::new());

/// A name a test holds operations by, the gate they wait at, and how many have arrived at it.
#[cfg(test)]
pub(crate) type Held = (
    String,
    Arc<tokio::sync::Semaphore>,
    Arc<std::sync::atomic::AtomicUsize>,
);

/// Holds writes whose path, followed by `#` and the write's id, contains `name` before their rename until permits are added; the hold
/// is lifted, and only this one, when the guard is dropped, also when a test fails. A name that
/// starts with `delete:` holds the deletes of a key (`delete:` and the key) at their start
/// instead. [`Pause::reached`] counts the operations that arrived and are held (or went through).
#[cfg(test)]
pub(crate) struct Pause {
    pub(crate) gate: Arc<tokio::sync::Semaphore>,
    arrived: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl Pause {
    pub(crate) fn new(name: &str) -> Self {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let arrived = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        PAUSES
            .lock()
            .unwrap()
            .push((name.to_string(), gate.clone(), arrived.clone()));
        Self { gate, arrived }
    }

    /// How many operations have arrived at the hold.
    pub(crate) fn reached(&self) -> usize {
        self.arrived.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Drop for Pause {
    fn drop(&mut self) {
        // (a lock that a failed test poisoned is still usable here)
        let mut pauses = PAUSES.lock().unwrap_or_else(|e| e.into_inner());
        pauses.retain(|(_, gate, _)| !Arc::ptr_eq(gate, &self.gate));
        // (and a write still held is let go, so its task ends)
        self.gate.add_permits(1 << 16);
    }
}

#[cfg(test)]
async fn pause_for_tests(path: &Path, id: u64) {
    pause_matching(&format!("{}#{id}", path.display())).await;
}

/// Holds the operation described by `text` (a write's path and id, or `delete:` and a key) at
/// the gate of the first test hold whose name it contains.
#[cfg(test)]
async fn pause_matching(text: &str) {
    // (the separators of the platform and of the name a test gives are the same)
    let slashes = |text: &str| text.replace('\\', "/");
    // (a hold named `delete:` or `rename:` is for those operations, the others for writes)
    let kind = |text: &str| {
        ["delete:", "rename:"]
            .into_iter()
            .find(|k| text.starts_with(k))
    };
    let deletes = kind(text);
    let held = PAUSES
        .lock()
        .unwrap()
        .iter()
        .find(|(name, _, _)| kind(name) == deletes && slashes(text).contains(&slashes(name)))
        .map(|(_, gate, arrived)| (gate.clone(), arrived.clone()));
    if let Some((gate, arrived)) = held {
        arrived.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        gate.acquire().await.unwrap().forget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_file_moves_the_file_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::local(dir.path().join("store"));
        let source = dir.path().join("made.zip");
        tokio::fs::write(&source, b"backup").await.unwrap();
        storage.put_file("b.zip", &source).await.unwrap();
        assert!(!source.exists());
        let stored = tokio::fs::read(dir.path().join("store/b.zip"))
            .await
            .unwrap();
        assert_eq!(stored, b"backup");
    }

    /// What `put_file` does across file systems, where a move doesn't work.
    #[tokio::test]
    async fn a_copy_takes_its_name_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("made.zip");
        let target = dir.path().join("store").join("b.zip");
        tokio::fs::create_dir(target.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, b"backup").await.unwrap();
        tokio::fs::write(&target, b"older").await.unwrap();
        copy_into_place(&source, &target).await.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"backup");
        let names: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["b.zip"]);
    }

    /// A file that can't take its name leaves no temporary copy, which would be listed among
    /// the backups, and keeps its source.
    #[tokio::test]
    async fn put_file_that_fails_leaves_no_copy_behind() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        // a directory with something in it has the name: neither the move nor the copy fits
        tokio::fs::create_dir_all(root.join("b.zip/inside"))
            .await
            .unwrap();
        let storage = Storage::local(&root);
        let source = dir.path().join("made.zip");
        tokio::fs::write(&source, b"backup").await.unwrap();
        assert!(storage.put_file("b.zip", &source).await.is_err());
        assert!(source.exists());
        let names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["b.zip"]);
    }

    /// The removal of a record's files leaves a write that is under way for it alone: its file is
    /// stored once it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_records_files_leaves_a_write_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let pause = Pause::new("under-way/f.bin");
        let folder = dir.path().join("c").join("under-way");
        let put = {
            let storage = storage.clone();
            tokio::spawn(async move {
                storage
                    .put("c/under-way/f.bin", Bytes::from_static(b"x"))
                    .await
            })
        };
        for _ in 0..1000 {
            if pause.reached() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(pause.reached(), 1, "the write was never held");
        storage
            .delete_prefix_except("c/under-way", &[])
            .await
            .unwrap();
        pause.gate.add_permits(1);
        put.await.unwrap().unwrap();
        assert!(folder.join("f.bin").exists());
    }

    /// Two storages keep their files in the same place when they name the same directory, or the
    /// same bucket at the same endpoint, whatever else differs (credentials, say).
    #[test]
    fn the_same_place_is_the_same_directory_or_bucket() {
        let s3 = |endpoint: &str, bucket: &str, secret: &str| {
            Storage::s3(s3::Config {
                endpoint: endpoint.into(),
                bucket: bucket.into(),
                region: "us-east-1".into(),
                access_key: "key".into(),
                secret: secret.into(),
                force_path_style: true,
            })
        };
        let a = s3("https://s3.example.com", "files", "one");
        assert!(a.same_place(&s3("https://S3.example.com/", "files", "two")));
        assert!(!a.same_place(&s3("https://s3.example.com", "other", "one")));
        assert!(!a.same_place(&s3("https://s3.example.org", "files", "one")));
        assert!(Storage::local("/a").same_place(&Storage::local("/a")));
        assert!(!Storage::local("/a").same_place(&Storage::local("/b")));
        assert!(!Storage::local("/a").same_place(&a));
    }

    /// A pause named with `/` holds a path written with `\` (Windows), and not another one.
    #[tokio::test]
    async fn a_pause_matches_a_path_whatever_its_separators() {
        let pause = Pause::new("pause-separators/f1.bin#2");
        let held = |path: &'static str, id: u64| async move {
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                pause_for_tests(Path::new(path), id),
            )
            .await
            .is_err()
        };
        assert!(held("c\\pause-separators\\f1.bin", 2).await);
        assert!(held("c/pause-separators/f1.bin", 2).await);
        assert!(!held("c\\pause-separators\\f2.bin", 2).await);
        assert!(!held("c\\pause-separators\\f1.bin", 3).await);
        drop(pause);
    }

    /// A delete that comes while a write is renaming its file waits for it, and removes the file
    /// once it is there: it doesn't give up and mark a write that has decided to publish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delete_waits_for_a_write_that_is_renaming() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let path = dir.path().join("c").join("renaming").join("f.bin");
        let pause = Pause::new(&format!("rename:{}", path.display()));
        let put = {
            let storage = storage.clone();
            tokio::spawn(async move {
                storage
                    .put("c/renaming/f.bin", Bytes::from_static(b"x"))
                    .await
            })
        };
        // (bounded, and a write that failed before it got there is said, not waited for)
        for _ in 0..1000 {
            assert!(
                !put.is_finished(),
                "the write ended before it reached the rename"
            );
            if pause.reached() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(pause.reached() > 0, "the write did not reach the rename");
        let delete = {
            let storage = storage.clone();
            tokio::spawn(async move { storage.delete("c/renaming/f.bin").await })
        };
        // (past what a delete waits for a write: it goes on waiting, as the write has decided)
        tokio::time::sleep(WRITE_WAIT * 2).await;
        assert!(!delete.is_finished());
        pause.gate.add_permits(1);
        put.await.unwrap().unwrap();
        delete.await.unwrap().unwrap();
        assert!(!path.exists(), "the file was published after the delete");
    }

    /// A write whose caller was stopped still moves the revision of the usage figures, once it
    /// has stored its file (the dashboard counts what is on disk).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_the_caller_stopped_still_moves_the_revision() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::local(dir.path());
        let Storage::Local(local) = &storage else {
            unreachable!()
        };
        let pause = Pause::new("revision-late/");
        let folder = dir.path().join("c").join("revision-late");
        let before = local.changes();
        {
            let mut put = Box::pin(storage.put("c/revision-late/f.bin", Bytes::from_static(b"x")));
            for _ in 0..1000 {
                let _ = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(put.as_mut().poll(cx).is_ready())
                })
                .await;
                let held = std::fs::read_dir(&folder)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(".tmp-"));
                if held {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        // (the caller is gone; the write is let through)
        pause.gate.add_permits(1);
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        assert!(folder.join("f.bin").exists());
        assert_ne!(local.changes(), before);
    }

    /// A file renamed or removed while the folder is listed (a backup being finished) is skipped,
    /// not an error.
    #[tokio::test]
    async fn listing_survives_files_that_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::local(dir.path());
        let path = dir.path().to_path_buf();
        let churn = tokio::spawn(async move {
            for i in 0..400 {
                let tmp = path.join(format!(".tmp-{i}"));
                tokio::fs::write(&tmp, b"x").await.unwrap();
                tokio::fs::rename(&tmp, path.join(format!("b{i}.zip")))
                    .await
                    .unwrap();
                tokio::fs::remove_file(path.join(format!("b{i}.zip")))
                    .await
                    .unwrap();
            }
        });
        while !churn.is_finished() {
            storage.list_root().await.unwrap();
            tokio::task::yield_now().await;
        }
        churn.await.unwrap();
    }

    /// A storage made by a settings reload never reports the change count of an earlier one, so
    /// a usage figure measured under the old one is not taken for current.
    #[tokio::test]
    async fn change_counts_differ_between_storages() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (Storage::local(dir.path()), Storage::local(dir.path()));
        let counts = |s: &Storage| match s {
            Storage::Local(l) => l.changes(),
            _ => unreachable!(),
        };
        let before = counts(&old);
        assert_ne!(before, counts(&new));
        old.put("c/r/a.txt", Bytes::from_static(b"x"))
            .await
            .unwrap();
        new.put("c/r/b.txt", Bytes::from_static(b"x"))
            .await
            .unwrap();
        // one write each: the counts are equal, the storages are not
        assert_eq!(counts(&old).1, counts(&new).1);
        assert_ne!(counts(&old), counts(&new));
        assert_ne!(counts(&old), before);
    }

    #[tokio::test]
    async fn roundtrip_and_safety() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::local(dir.path());

        storage
            .put("c1/r1/a_x.txt", Bytes::from_static(b"hello"))
            .await
            .unwrap();
        assert_eq!(
            storage.read("c1/r1/a_x.txt").await.unwrap().unwrap(),
            b"hello"
        );
        let object = storage.open("c1/r1/a_x.txt").await.unwrap().unwrap();
        assert_eq!(object.size, Some(5));
        assert!(storage.exists("c1/r1/a_x.txt").await.unwrap());
        storage.check().await.unwrap();
        assert!(storage.read("c1/r1/missing.txt").await.unwrap().is_none());

        storage.delete("c1/r1/a_x.txt").await.unwrap();
        storage.delete("c1/r1/a_x.txt").await.unwrap(); // idempotent
        storage
            .put("c1/r1/thumbs_b/100x100_b.png", Bytes::from_static(b"x"))
            .await
            .unwrap();
        storage.delete_prefix("c1/r1").await.unwrap();
        assert!(!dir.path().join("c1/r1").exists());

        for bad in [
            "../x",
            "c1/../../etc/passwd",
            "c1//x",
            "/abs",
            "c1/.hidden",
            "c1/a b",
            "c1/r1/x\\y",
        ] {
            assert!(
                storage.put(bad, Bytes::from_static(b"x")).await.is_err(),
                "{bad}"
            );
            assert!(storage.read(bad).await.is_err(), "{bad}");
        }
    }
}
