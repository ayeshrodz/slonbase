//! Backups: zip archives of the database and the local files, compatible with
//! PocketBase's backups API (`/api/backups`) and dashboard.
//!
//! slonbase can't rely on `pg_dump` (not in the `scratch` image, and it must match the
//! server's version), so it exports its own tables with `COPY ... TO STDOUT` (the text
//! format, portable across PostgreSQL versions) in one repeatable-read snapshot:
//! - the collections and the params (settings and the auth secret) system tables,
//! - every collection's table (records, including superusers and linked accounts),
//! - and the local storage files, when files aren't stored in S3.
//!
//! Short-lived state (realtime events, OTPs, MFA sessions, logs) isn't included. A restore
//! replaces the tables in one transaction (recreating them from the restored collections)
//! and the local files, then every instance reloads collections, settings and the auth
//! secret. Backups are stored in the backups directory, or in the S3 bucket of the
//! `backups.s3` settings.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::extract::Query;
use anyhow::{Context, Result, bail};
use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as UrlPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::{GenericClient, Transaction};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::app::App;
use crate::auth::{RequestAuth, TokenType, try_authenticate_as};
use crate::collections::model::Collection;
use crate::collections::schema::{self, table_ref};
use crate::collections::store;
use crate::core::Core;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::filter::quote_ident;
use crate::hooks::DataEvent;
use crate::migrations::{MIGRATIONS, SCHEMA_LOCK_KEY};
use crate::storage::Storage;

const MANIFEST: &str = "slonbase-backup.json";
const FORMAT: &str = "slonbase-backup";
const FORMAT_VERSION: u32 = 1;
/// Held (as a session lock) while a backup or restore runs on any instance.
const BACKUP_LOCK_KEY: i64 = SCHEMA_LOCK_KEY + 1;
/// System tables in backups; the others are rebuilt or short-lived.
/// The applied migrations go with the collections they created; backups made before they
/// existed (0.2 and older) leave the current list alone when restored.
const SYSTEM_TABLES: &[&str] = &[
    "collections",
    "params",
    "app_migrations",
    "assets",
    "history",
];
/// Names of automatic backups start with this.
pub const AUTO_PREFIX: &str = "auto_backup_";

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    format: String,
    version: u32,
    /// The last applied system migration.
    migration: i32,
    created: String,
    slonbase: String,
    tables: Vec<TableEntry>,
    /// Whether `storage/` holds the local files.
    storage: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct TableEntry {
    schema: String,
    table: String,
    columns: Vec<String>,
    file: String,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("Try again later - another backup or restore is already in progress.")]
    Busy,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
    /// From a hook handler.
    #[error("{}", .0.message)]
    Api(ApiError),
}

impl From<BackupError> for ApiError {
    fn from(err: BackupError) -> Self {
        match err {
            BackupError::Busy => ApiError::bad_request(err.to_string()),
            BackupError::Invalid(message) => ApiError::bad_request(message),
            BackupError::Other(err) => ApiError::internal(err),
            BackupError::Api(err) => err,
        }
    }
}

/// `{name}.zip` with lowercase letters, digits, `_` and `-` (PocketBase's rule).
pub fn valid_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".zip") else {
        return false;
    };
    !stem.is_empty()
        && name.len() <= 150
        && stem
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Where backups are stored: the `backups.s3` bucket, or the backups directory.
pub fn storage(core: &Core) -> Storage {
    let settings = core.settings();
    if settings.backups.s3.enabled {
        Storage::s3(settings.backups.s3.config())
    } else {
        Storage::local(&core.backups_dir)
    }
}

/// The scratch folders of a backup or a restore, which hold the backup lock while they use them.
const SCRATCH_PREFIX: &str = ".tmp-";
/// The scratch folders of uploads, which don't.
const UPLOAD_PREFIX: &str = ".upload-";
/// How long an upload's folder has to go untouched before it counts as left behind.
const UPLOAD_ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// A scratch directory next to the backups, removed when dropped (not when the process is
/// killed: [`remove_leftovers`] does that later).
struct TempDir(PathBuf);

impl TempDir {
    async fn new(core: &Core, prefix: &str) -> Result<Self> {
        let path = core
            .backups_dir
            .join(format!("{prefix}{}", crate::ids::random_id(12)));
        tokio::fs::create_dir_all(&path)
            .await
            .with_context(|| format!("failed to create {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Holds the instance's and the database-wide backup locks. The database-wide one is held by
/// a transaction (`pg_advisory_xact_lock`) kept open on one connection for the backup, so it
/// is released with the transaction, and works through a pooler in transaction mode (a
/// session lock would be taken and released on different server connections there).
struct Locks<'a> {
    _local: tokio::sync::MutexGuard<'a, ()>,
    client: Option<deadpool_postgres::Client>,
}

impl Locks<'_> {
    /// Keeps collections as they are, on every instance, until [`Locks::let_collections_change`]:
    /// takes the schema lock in a savepoint of the lock's transaction.
    ///
    /// A backup takes it before the transaction it copies in: a table rewritten after that
    /// one's snapshot reads as empty to it. It must not be the first statement of that
    /// transaction either, as the snapshot is taken before the wait.
    async fn hold_collections(&self) -> Result<()> {
        let client = self.client.as_ref().context("the locks were released")?;
        // (a change of a large table takes as long as it takes, and so does the copy, with
        // this transaction idle)
        client
            .batch_execute(
                "SAVEPOINT collections;
                 SET LOCAL statement_timeout = 0;
                 SET LOCAL lock_timeout = 0;
                 SET LOCAL idle_in_transaction_session_timeout = 0",
            )
            .await?;
        client
            .execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
            .await?;
        Ok(())
    }

    async fn let_collections_change(&self) -> Result<()> {
        let client = self.client.as_ref().context("the locks were released")?;
        client
            .batch_execute("ROLLBACK TO SAVEPOINT collections")
            .await?;
        Ok(())
    }

    async fn release(mut self) {
        if let Some(client) = self.client.take() {
            if client.batch_execute("ROLLBACK").await.is_err() {
                // not back to the pool inside a transaction
                let _ = deadpool_postgres::Object::take(client);
            }
        }
    }
}

impl Drop for Locks<'_> {
    fn drop(&mut self) {
        // dropped without `release` (an early return, a panic): the connection, with its
        // open transaction, must not go back to the pool
        if let Some(client) = self.client.take() {
            let _ = deadpool_postgres::Object::take(client);
        }
    }
}

async fn lock(core: &Core) -> Result<Locks<'_>, BackupError> {
    let local = core.backup_lock.try_lock().map_err(|_| BackupError::Busy)?;
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| BackupError::Other(crate::db::describe_pool_error(e)))?;
    client
        .batch_execute("BEGIN")
        .await
        .map_err(|e| BackupError::Other(e.into()))?;
    let locked: bool = match client
        .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&BACKUP_LOCK_KEY])
        .await
    {
        Ok(row) => row.get(0),
        Err(e) => {
            let _ = deadpool_postgres::Object::take(client);
            return Err(BackupError::Other(e.into()));
        }
    };
    if !locked {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(BackupError::Busy);
    }
    Ok(Locks {
        _local: local,
        client: Some(client),
    })
}

// ---------------------------------------------------------------------------
// leftovers

/// The scratch folders and temporary files a backup, a restore or an upload left behind: it was cut
/// short without running its cleanup (the process was killed). Those of a backup or restore are
/// only left over when nothing holds the backup lock.
async fn leftovers(core: &Core) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for (path, name) in folders(&core.backups_dir).await {
        if name.starts_with(SCRATCH_PREFIX)
            || (name.starts_with(UPLOAD_PREFIX) && abandoned(&path).await)
        {
            found.push(path);
        }
    }
    // the temporary file of a copy into the backups directory (see `Storage::put_file`); a
    // recent one may still be written, by an upload that takes no lock
    found.extend(abandoned_copies(&core.backups_dir).await);
    // the files a restore put beside the storage directory and never swapped in. (Not the
    // `-before-restore-` folder: after a crash between the two renames of the swap it holds
    // the only copy of the files.)
    let storage = core.local_storage_path();
    if let Some(parent) = storage.parent() {
        let prefix = beside_prefix(storage, "restoring");
        let staged = folders(parent).await.into_iter();
        // (not the folder of a restore that committed and whose swap is still to be done: its
        // marker is there until the files are in place)
        let marked = staged_by_marker(storage);
        found.extend(
            staged
                .filter(|(_, name)| {
                    name.starts_with(&prefix)
                        && match &marked {
                            Marked::No => true,
                            Marked::Folder(wanted) => name != wanted,
                            // (whose files they are can't be told: none are removed)
                            Marked::Unreadable => false,
                        }
                })
                .map(|(path, _)| path),
        );
    }
    found
}

/// The temporary files in `dir` that nothing wrote for [`UPLOAD_ABANDONED_AFTER`].
async fn abandoned_copies(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return found;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let temporary = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(SCRATCH_PREFIX));
        if !temporary || !entry.file_type().await.is_ok_and(|t| t.is_file()) {
            continue;
        }
        let modified = entry.metadata().await.and_then(|m| m.modified()).ok();
        if modified
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= UPLOAD_ABANDONED_AFTER)
        {
            found.push(entry.path());
        }
    }
    found
}

/// The folders in `dir`, with their names (none if it can't be read).
async fn folders(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return found;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_type().await.is_ok_and(|t| t.is_dir()) {
            if let Ok(name) = entry.file_name().into_string() {
                found.push((entry.path(), name));
            }
        }
    }
    found
}

/// Whether nothing in an upload's folder was written for [`UPLOAD_ABANDONED_AFTER`]. (A folder
/// that can't be read is kept.)
async fn abandoned(folder: &Path) -> bool {
    let mut paths = vec![folder.to_path_buf()];
    let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        paths.push(entry.path());
    }
    for path in paths {
        let age = tokio::fs::metadata(&path)
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_none_or(|age| age < UPLOAD_ABANDONED_AFTER) {
            return false;
        }
    }
    true
}

/// Removes the [`leftovers`]. Only with the backup lock held: it keeps off the folders a
/// backup or restore is using, here or on another instance that shares the directory.
async fn remove_leftovers(core: &Core) {
    // (before the staged files of a restore that committed are taken for leftovers)
    let _ = recover_swap(core).await;
    for path in leftovers(core).await {
        let removed = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if meta.is_file() => tokio::fs::remove_file(&path).await,
            _ => tokio::fs::remove_dir_all(&path).await,
        };
        match removed {
            Ok(()) => tracing::info!(
                path = %path.display(),
                "removed what an interrupted backup or restore left behind"
            ),
            Err(err) => tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to remove what an interrupted backup or restore left behind"
            ),
        }
    }
}

/// [`remove_leftovers`] when the server starts. The lock is only taken when there is something
/// to remove; while a backup or restore holds it, that one removes them.
pub(crate) async fn remove_leftovers_at_start(core: &Core) {
    let interrupted = tokio::fs::try_exists(pending_marker(core.local_storage_path()))
        .await
        .unwrap_or(false);
    if !interrupted && leftovers(core).await.is_empty() {
        return;
    }
    match lock(core).await {
        Ok(locks) => {
            remove_leftovers(core).await;
            locks.release().await;
        }
        Err(BackupError::Busy) => {}
        Err(err) => tracing::warn!(error = %err, "failed to lock for removing leftovers"),
    }
}

// ---------------------------------------------------------------------------
// creating

async fn copy_out(tx: &Transaction<'_>, sql: &str, path: &Path) -> Result<()> {
    let stream = tx.copy_out(sql).await?;
    futures_util::pin_mut!(stream);
    let mut file = tokio::fs::File::create(path).await?;
    while let Some(chunk) = stream.next().await {
        file.write_all(&chunk?).await?;
    }
    file.flush().await?;
    Ok(())
}

fn record_columns(c: &Collection) -> Vec<String> {
    // (generated columns are computed again as the rows go in)
    c.fields
        .iter()
        .filter(|f| !f.is_generated())
        .map(|f| f.name.clone())
        .collect()
}

/// Creates a backup named `name` (which must be valid), through the `on_backup_create`
/// handlers (which can change the name).
pub async fn create(core: &Arc<Core>, name: &str) -> Result<(), BackupError> {
    let e = DataEvent::new(core, backup_data(name));
    let result: Arc<std::sync::Mutex<Option<BackupError>>> = Default::default();
    {
        let result = result.clone();
        core.hooks
            .clone()
            .on_backup_create
            .trigger(None, e, move |e| async move {
                if let Err(err) = create_unhooked(&e.core, e.str("name")).await {
                    *result.lock().expect("backup lock") = Some(err);
                    return Err(ApiError::bad_request("The backup failed."));
                }
                Ok(e)
            })
            .await
    }
    .map_err(|err| {
        result
            .lock()
            .expect("backup lock")
            .take()
            .unwrap_or(BackupError::Api(err))
    })?;
    Ok(())
}

/// A backup hook's `data`: the backup's name, and what to leave out (accepted for
/// PocketBase's hooks; slonbase backups always contain the database and the files).
fn backup_data(name: &str) -> serde_json::Map<String, Value> {
    crate::hooks::data([("name", name.into()), ("exclude", json!([]))])
}

async fn create_unhooked(core: &Core, name: &str) -> Result<(), BackupError> {
    if !valid_name(name) {
        return Err(BackupError::Invalid("Invalid backup name.".into()));
    }
    if core.backup_sealer.is_none() && core.backup_encryption_required {
        return Err(BackupError::Invalid(UNENCRYPTED_REFUSED.into()));
    }
    let target = storage(core);
    if target.exists(name).await.map_err(BackupError::Other)? {
        return Err(BackupError::Invalid(format!(
            "A backup named {name:?} already exists."
        )));
    }
    let locks = lock(core).await?;
    remove_leftovers(core).await;
    let result = create_locked(core, name, &target, &locks).await;
    locks.release().await;
    result.map_err(BackupError::Other)
}

async fn create_locked(core: &Core, name: &str, target: &Storage, locks: &Locks<'_>) -> Result<()> {
    let started = std::time::Instant::now();
    let tmp = TempDir::new(core, SCRATCH_PREFIX).await?;
    tokio::fs::create_dir_all(tmp.0.join("db")).await?;

    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    // (before the snapshot; the zip and the upload go on without it)
    locks.hold_collections().await?;
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    // a backup of a big table takes as long as it takes
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    let migration: i32 = tx
        .query_one(
            "SELECT COALESCE(max(version), 0) FROM _slonbase.migrations",
            &[],
        )
        .await?
        .get(0);

    let mut tables = Vec::new();
    for table in SYSTEM_TABLES {
        let columns: Vec<String> = tx
            .query(
                "SELECT column_name::text FROM information_schema.columns
                 WHERE table_schema = '_slonbase' AND table_name = $1 ORDER BY ordinal_position",
                &[table],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        let file = format!("db/_slonbase.{table}.copy");
        let list = columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        copy_out(
            &tx,
            &format!("COPY (SELECT {list} FROM _slonbase.{table}) TO STDOUT"),
            &tmp.0.join(&file),
        )
        .await?;
        tables.push(TableEntry {
            schema: "_slonbase".into(),
            table: table.to_string(),
            columns,
            file,
        });
    }
    let registry = store::load_with(&tx, core.secrets_key()).await?;
    // views hold no data: they're recreated from their definitions
    for (i, c) in registry
        .all()
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_view())
    {
        let columns = record_columns(c);
        let file = format!("db/collection-{i}.copy");
        let list = columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        copy_out(
            &tx,
            // in insertion order, so restored records keep it
            &format!(
                "COPY (SELECT {list} FROM {} ORDER BY _seq) TO STDOUT",
                table_ref(&c.name)
            ),
            &tmp.0.join(&file),
        )
        .await?;
        tables.push(TableEntry {
            schema: "slonbase".into(),
            table: c.name.clone(),
            columns,
            file,
        });
    }
    tx.commit().await?;
    drop(client);
    locks.let_collections_change().await?;

    let local_files = match core.storage().as_ref() {
        Storage::Local(local) => Some(local.root().to_path_buf()),
        _ => None,
    };
    let manifest = Manifest {
        format: FORMAT.into(),
        version: FORMAT_VERSION,
        migration,
        created: crate::datetime::format(&chrono::Utc::now()),
        slonbase: env!("CARGO_PKG_VERSION").into(),
        tables,
        storage: local_files.is_some(),
    };
    let archive = tmp.0.join("archive.zip");
    let (dir, archive_path) = (tmp.0.clone(), archive.clone());
    tokio::task::spawn_blocking(move || {
        write_zip(&archive_path, &manifest, &dir, local_files.as_deref())
    })
    .await??;
    let stored = sealed(core, &archive).await?;
    target.put_file(name, &stored).await?;
    tracing::info!(
        backup = %name,
        encrypted = core.backup_sealer.is_some(),
        elapsed = ?started.elapsed(),
        "created a backup"
    );
    Ok(())
}

/// The file to store for an archive: encrypted for the backups recipient or with the backups
/// encryption key, when there's one (see [`crate::backup_crypt`]).
async fn sealed(core: &Core, archive: &Path) -> Result<PathBuf> {
    let Some(sealer) = core.backup_sealer.clone() else {
        if core.backup_encryption_required {
            bail!(
                "backups must be encrypted (security.require_backup_encryption): set \
                 backups.recipient (from `slonbase backup keygen`) or backups.encryption_key"
            );
        }
        return Ok(archive.to_path_buf());
    };
    let (src, dst) = (archive.to_path_buf(), archive.with_extension("enc"));
    let out = dst.clone();
    tokio::task::spawn_blocking(move || crate::backup_crypt::encrypt_file(&src, &out, &sealer))
        .await??;
    Ok(dst)
}

const UNENCRYPTED_REFUSED: &str = "Backups must be encrypted (security.require_backup_encryption), \
     and no backups recipient or encryption key is set.";

/// The secret half of an offline backup key, given for one restore.
pub type RestoreIdentity = Option<Arc<crate::backup_crypt::Identity>>;

/// The archive of a stored or uploaded backup: the file itself, or decrypted next to it when
/// it's encrypted (with the backups encryption key, or `identity`).
async fn opened(
    core: &Core,
    file: &Path,
    identity: RestoreIdentity,
) -> Result<PathBuf, BackupError> {
    use crate::backup_crypt::{DecryptError, Keys};
    let key = core.backup_key.clone();
    let file = file.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<PathBuf, BackupError> {
        if !crate::backup_crypt::is_encrypted(&file).map_err(BackupError::Other)? {
            return Ok(file);
        }
        let archive = file.with_extension("decrypted.zip");
        let keys = Keys {
            passphrase: key.as_deref(),
            identity: identity.as_deref(),
        };
        match crate::backup_crypt::decrypt_file(&file, &archive, &keys) {
            Ok(()) => Ok(archive),
            Err(DecryptError::Other(e)) => Err(BackupError::Other(e)),
            // unsupported, a wrong or missing key, or a damaged file: the request's fault
            Err(e) => Err(BackupError::Invalid(capitalized(&e.to_string()))),
        }
    })
    .await
    .map_err(|e| BackupError::Other(e.into()))?
}

/// A message as a sentence.
fn capitalized(message: &str) -> String {
    let mut chars = message.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn write_zip(path: &Path, manifest: &Manifest, dir: &Path, files: Option<&Path>) -> Result<()> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let mut zip = zip::ZipWriter::new(std::fs::File::create(path)?);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    zip.start_file(MANIFEST, options)?;
    let listing = serde_json::to_vec_pretty(manifest)?;
    // a backup is restorable only if its manifest can be read back (see [`MAX_MANIFEST`])
    anyhow::ensure!(
        listing.len() as u64 <= MAX_MANIFEST,
        "the schema is too large to back up: its listing takes {} MiB, more than {} MiB",
        listing.len() >> 20,
        MAX_MANIFEST >> 20
    );
    zip.write_all(&listing)?;
    for table in &manifest.tables {
        zip.start_file(&table.file, options)?;
        std::io::copy(&mut std::fs::File::open(dir.join(&table.file))?, &mut zip)?;
    }
    let mut gone = 0u64;
    if let Some(root) = files {
        let mut stack = vec![root.to_path_buf()];
        while let Some(current) = stack.pop() {
            let entries = match std::fs::read_dir(&current) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let file_name = entry.file_name().to_string_lossy().to_string();
                if file_name.starts_with('.') {
                    continue; // temp files
                }
                if entry.file_type()?.is_dir() {
                    stack.push(path);
                    continue;
                }
                let relative = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                // already compressed formats are stored as is
                let stored = matches!(
                    relative.rsplit('.').next(),
                    Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "zip" | "gz" | "mp4" | "pdf")
                );
                let entry_options = if stored {
                    options.compression_method(zip::CompressionMethod::Stored)
                } else {
                    options
                };
                // opened before the entry is started: a file deleted or replaced since it was
                // listed is left out, not archived empty
                let mut file = match std::fs::File::open(&path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        gone += 1;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                zip.start_file(format!("storage/{relative}"), entry_options)?;
                std::io::copy(&mut file, &mut zip)?;
            }
        }
    }
    if gone > 0 {
        tracing::warn!(
            files = gone,
            "files were deleted while the backup was made, and aren't in it"
        );
    }
    zip.finish()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// restoring

/// The most bytes read from a backup's manifest: it lists every table and column, so it grows
/// with the schema (about 1 KB for a table of ten columns); this leaves room for installations
/// of thousands of collections and still keeps a crafted archive from filling the memory.
const MAX_MANIFEST: u64 = 64 << 20;

/// Reads the manifest and checks the archive is a backup this version can restore.
fn read_manifest(path: &Path) -> Result<Manifest, BackupError> {
    let invalid = || BackupError::Invalid("The file isn't a slonbase backup.".into());
    let file = std::fs::File::open(path).map_err(|e| BackupError::Other(e.into()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| invalid())?;
    let mut entry = archive.by_name(MANIFEST).map_err(|_| invalid())?;
    // read one byte past the limit: an entry that size or larger is refused, and reading an
    // entry to its end is what makes the ZIP reader check its CRC
    let mut raw = String::new();
    let read = std::io::Read::read_to_string(
        &mut std::io::Read::take(&mut entry, MAX_MANIFEST + 1),
        &mut raw,
    )
    .map_err(|_| invalid())?;
    if read as u64 > MAX_MANIFEST {
        return Err(invalid());
    }
    let manifest: Manifest = serde_json::from_str(&raw).map_err(|_| invalid())?;
    if manifest.format != FORMAT {
        return Err(invalid());
    }
    let current = MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0);
    if manifest.version > FORMAT_VERSION || manifest.migration > current {
        return Err(BackupError::Invalid(format!(
            "The backup was created by a newer slonbase ({}); upgrade to restore it.",
            manifest.slonbase
        )));
    }
    for table in &manifest.tables {
        check_table_file(&table.file)?;
    }
    Ok(manifest)
}

/// A manifest's `file` names an entry of the archive's `db/` folder. It's joined onto the
/// extraction directory and read by `COPY`, so it must stay inside it: relative, no `..`, no
/// root or drive prefix.
fn check_table_file(file: &str) -> Result<(), BackupError> {
    use std::path::Component;
    let path = Path::new(file);
    let inside = path.components().next() == Some(Component::Normal("db".as_ref()))
        && path.components().count() > 1
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && !file.contains(['\\', '\0']);
    if inside {
        Ok(())
    } else {
        Err(BackupError::Invalid(
            "The file isn't a slonbase backup: a table points outside the archive.".into(),
        ))
    }
}

/// The path of a table's data file in the extracted backup, which must be a regular file (not
/// a link) inside `dir`.
fn table_file(dir: &Path, file: &str) -> Result<PathBuf, Unreadable> {
    check_table_file(file).map_err(|e| Unreadable(e.to_string()))?;
    let path = dir.join(file);
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|_| Unreadable("The backup is missing a table's data.".into()))?;
    if !meta.is_file() {
        return Err(Unreadable(
            "The file isn't a slonbase backup: a table's data isn't a file.".into(),
        ));
    }
    Ok(path)
}

/// The most entries a backup may hold.
const MAX_ENTRIES: usize = 2_000_000;
/// Free disk space left alone when extracting a backup.
const EXTRACT_MARGIN: u64 = 256 << 20;

/// Extracts the database files and the local files (`storage/`) into `dir`, to at most the
/// free space of its file system (less a margin): a small, hostile archive that expands to
/// terabytes is refused as it grows, before it fills the disk.
fn extract(path: &Path, dir: &Path) -> Result<()> {
    extract_zip(path, dir, kept)
}

/// What is extracted of a backup: the database files and the local files.
fn kept(name: &Path) -> bool {
    name.starts_with("db") || name.starts_with("storage")
}

/// Extracts the files of a zip archive that `keep` accepts into `dir`, to at most the free space
/// of its file system (less a margin) and [`MAX_ENTRIES`] entries: a small, hostile archive that
/// expands to terabytes is refused as it grows, before it fills the disk. Backups, and the
/// PocketBase backups `import-pocketbase` reads, are extracted this way.
pub(crate) fn extract_zip(path: &Path, dir: &Path, keep: impl Fn(&Path) -> bool) -> Result<()> {
    let budget = crate::storage_info::disk_space(dir)
        .map(|(free, _)| free.saturating_sub(EXTRACT_MARGIN))
        .unwrap_or(u64::MAX);
    extract_within(path, dir, budget, MAX_ENTRIES, keep)
}

/// [`extract_zip`] with explicit limits on the bytes written (counted as they're written, not as
/// the archive declares them) and on the number of entries.
fn extract_within(
    path: &Path,
    dir: &Path,
    max_bytes: u64,
    max_entries: usize,
    keep: impl Fn(&Path) -> bool,
) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    if archive.len() > max_entries {
        bail!("the backup has too many files ({})", archive.len());
    }
    let mut left = max_bytes;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        // rejects absolute paths and `..`
        let Some(name) = entry.enclosed_name() else {
            bail!("invalid path in the backup: {:?}", entry.name());
        };
        if entry.is_dir() || !keep(&name) {
            continue;
        }
        let target = dir.join(&name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let written = std::io::copy(
            &mut std::io::Read::take(&mut entry, left.saturating_add(1)),
            &mut std::fs::File::create(&target)?,
        )?;
        if written > left {
            bail!(
                "the backup expands to more than the free disk space allows ({} MB)",
                max_bytes >> 20
            );
        }
        left -= written;
    }
    Ok(())
}

async fn copy_in(tx: &Transaction<'_>, sql: &str, path: &Path) -> Result<u64> {
    let sink = tx.copy_in(sql).await?;
    futures_util::pin_mut!(sink);
    let mut file = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        sink.send(bytes::Bytes::copy_from_slice(&buf[..n])).await?;
    }
    Ok(sink.finish().await?)
}

/// Replaces the data with the backup `name`, through the `on_backup_restore` handlers.
pub async fn restore(core: &Arc<Core>, name: &str) -> Result<(), BackupError> {
    restore_with(core, name, None).await
}

/// [`restore`], with the identity file of a backup encrypted for an offline key.
pub async fn restore_with(
    core: &Arc<Core>,
    name: &str,
    identity: RestoreIdentity,
) -> Result<(), BackupError> {
    let e = DataEvent::new(core, backup_data(name));
    let result: Arc<std::sync::Mutex<Option<BackupError>>> = Default::default();
    {
        let result = result.clone();
        core.hooks
            .clone()
            .on_backup_restore
            .trigger(None, e, move |e| async move {
                if let Err(err) = restore_unhooked(&e.core, e.str("name"), identity).await {
                    *result.lock().expect("backup lock") = Some(err);
                    return Err(ApiError::bad_request("The restore failed."));
                }
                Ok(e)
            })
            .await
    }
    .map_err(|err| {
        result
            .lock()
            .expect("backup lock")
            .take()
            .unwrap_or(BackupError::Api(err))
    })?;
    Ok(())
}

/// Restoring a backup replaces every collection: never from inside a collection change.
const RESTORE_IN_HOOK: &str = "A backup can't be restored from a collection hook.";

async fn restore_unhooked(
    core: &Arc<Core>,
    name: &str,
    identity: RestoreIdentity,
) -> Result<(), BackupError> {
    if !valid_name(name) {
        return Err(BackupError::Invalid("Invalid backup name.".into()));
    }
    // (the lock refuses it too; this says so before any work is done)
    if core.schema_lock.inside_change() {
        return Err(BackupError::Invalid(RESTORE_IN_HOOK.into()));
    }
    let source = storage(core);
    let locks = lock(core).await?;
    remove_leftovers(core).await;
    let result = restore_locked(core, name, &source, identity).await;
    locks.release().await;
    result
}

async fn restore_locked(
    core: &Arc<Core>,
    name: &str,
    source: &Storage,
    identity: RestoreIdentity,
) -> Result<(), BackupError> {
    let started = std::time::Instant::now();
    let tmp = TempDir::new(core, SCRATCH_PREFIX).await?;
    let archive = tmp.0.join("archive.zip");
    {
        let object = source
            .open(name)
            .await?
            .ok_or_else(|| BackupError::Invalid("The backup doesn't exist.".into()))?;
        let mut stream = object.stream;
        let mut file = tokio::fs::File::create(&archive)
            .await
            .map_err(anyhow::Error::from)?;
        while let Some(chunk) = stream.next().await {
            file.write_all(&chunk.map_err(anyhow::Error::from)?)
                .await
                .map_err(anyhow::Error::from)?;
        }
        file.flush().await.map_err(anyhow::Error::from)?;
    }
    let archive = opened(core, &archive, identity).await?;
    let (path, dir) = (archive.clone(), tmp.0.clone());
    let manifest = tokio::task::spawn_blocking(move || -> Result<Manifest, BackupError> {
        let manifest = read_manifest(&path)?;
        extract(&path, &dir)?;
        Ok(manifest)
    })
    .await
    .map_err(|e| BackupError::Other(e.into()))??;

    // the restored files are put beside the storage directory first (copied if the temporary
    // directory is on another file system), so that after the database is restored, which
    // can't be undone, only two renames on one file system are left to do
    let staged = if manifest.storage {
        Some(
            stage_local_files(core, &tmp.0.join("storage"))
                .await
                .map_err(BackupError::Other)?,
        )
    } else {
        None
    };
    // written before the database is restored, and claimed by it in its transaction: the next
    // start finishes the swap if the process stops after the commit (see [`recover_swap`])
    let pending = match &staged {
        Some(staged) => Some(
            write_pending(core, staged)
                .await
                .map_err(BackupError::Other)?,
        ),
        None => None,
    };
    if let Err(err) = restore_database(core, &manifest, &tmp.0, pending.as_deref()).await {
        if let Some(lost) = err.downcast_ref::<CommitLost>() {
            // the database may hold the restored data: it is asked, and the staged files are
            // only removed when it says that the restore didn't commit
            let recovery = match &staged {
                Some(_) => recover_swap_after_lost_commit(core).await,
                None => Recovery::Unknown,
            };
            // (whatever committed is served from now on; other instances were told by it)
            let reloaded = after_restore(core).await;
            if matches!(recovery, Recovery::Finished | Recovery::FilesMissing) {
                tracing::warn!(
                    backup = %name,
                    error = %lost.0,
                    "the answer to the restore's commit was lost; the database says that it committed"
                );
                reloaded?;
                if matches!(recovery, Recovery::FilesMissing) {
                    return Err(BackupError::Other(anyhow::anyhow!(
                        "the database was restored, but the files to be put in place are gone"
                    )));
                }
                return Ok(());
            }
            if let Err(err) = reloaded {
                tracing::warn!(error = %format!("{err:#}"), "failed to reload after a restore");
            }
            return Err(BackupError::Other(err));
        }
        if let Some(staged) = &staged {
            let _ = tokio::fs::remove_dir_all(staged).await;
            let _ = tokio::fs::remove_file(pending_marker(core.local_storage_path())).await;
        }
        return Err(match err.downcast::<Unreadable>() {
            Ok(Unreadable(message)) => BackupError::Invalid(message),
            Err(err) => match dependent_object(&err) {
                Some(message) => BackupError::Invalid(message),
                None => BackupError::Other(err),
            },
        });
    }
    if core
        .restore_stops_before_swap
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(BackupError::Other(anyhow::anyhow!(
            "the restore was stopped before its files were swapped in"
        )));
    }
    if let Some(staged) = staged {
        // (a failure leaves the staged files and the marker: the swap is tried again by the
        // next backup or restore, or at the next start; they are not leftovers)
        swap_in_local_files(core, &staged)
            .await
            .map_err(BackupError::Other)?;
        finish_pending(core).await;
    }
    after_restore(core).await?;
    tracing::info!(backup = %name, elapsed = ?started.elapsed(), "restored a backup");
    Ok(())
}

/// Serves what the database holds after a restore.
async fn after_restore(core: &Arc<Core>) -> Result<()> {
    // collections created after the backup's version (e.g. new system collections)
    crate::collections::system::ensure_with(&core.pool, core.secrets_key()).await?;
    core.reload_and_notify_hooks().await?;
    Ok(())
}

/// The COMMIT of a restore got no answer: whether it committed is not known from the error.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CommitLost(String);

/// [`recover_swap`] right after a lost commit, when the connections of the pool may be gone too:
/// asked again for a while ([`Recovery::Unknown`] when it still can't be told: the files are then
/// kept for the next run).
async fn recover_swap_after_lost_commit(core: &Core) -> Recovery {
    for attempt in 0..10 {
        match recover_swap(core).await {
            Recovery::Unknown if attempt < 9 => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            recovery => return recovery,
        }
    }
    Recovery::Unknown
}

/// The message for a restore that a view, foreign key or other object outside slonbase stopped
/// by depending on a table it drops, with PostgreSQL's detail naming the object.
fn dependent_object(err: &anyhow::Error) -> Option<String> {
    let db = err.downcast_ref::<tokio_postgres::Error>()?.as_db_error()?;
    if *db.code() != tokio_postgres::error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST {
        return None;
    }
    let mut message = format!(
        "The restore can't drop a table that something else depends on: {}.",
        db.message()
    );
    if let Some(detail) = db.detail() {
        message.push(' ');
        message.push_str(detail);
        message.push('.');
    }
    message.push_str(" Nothing was changed. Drop it, restore, and create it again.");
    Some(message)
}

/// The error of a collection's rows that could not be copied back: when one of them breaks a
/// constraint of the collection, it names both, as the backup can't be restored as it is.
fn collection_not_restored(err: anyhow::Error, collection: &str) -> anyhow::Error {
    let broken = err
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::as_db_error)
        // (class 23: integrity constraint violation)
        .filter(|db| db.code().code().starts_with("23"));
    match broken {
        Some(db) => Unreadable(format!(
            "The backup can't be restored: a record of the {collection} collection breaks {}: {}. \
             Nothing was changed.",
            db.constraint().map_or_else(
                || "its definition".to_string(),
                |name| format!("the constraint {name:?}")
            ),
            db.message()
        ))
        .into(),
        None => err.context(format!("failed to restore the {collection} collection")),
    }
}

/// A backup whose settings or signing secret this installation's encryption key can't read
/// (rolled back before anything changes).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Unreadable(String);

async fn restore_database(
    core: &Core,
    manifest: &Manifest,
    dir: &Path,
    pending: Option<&str>,
) -> Result<()> {
    let _guard = core
        .schema_lock
        .exclusive()
        .await
        .map_err(|_| anyhow::anyhow!(RESTORE_IN_HOOK))?;
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
        .await?;
    // no realtime events for the restored rows (instances reload after it)
    // (nor history entries: the history itself is restored)
    tx.batch_execute("SET LOCAL slonbase.realtime = off; SET LOCAL slonbase.history = off")
        .await?;

    let current = store::load_with(&tx, core.secrets_key()).await?;
    // views first: they depend on the tables (and each is dropped before the views it reads)
    let (views, tables): (Vec<_>, Vec<_>) = current.all().iter().partition(|c| c.is_view());
    store::drop_views(&tx, views.iter().map(|c| c.as_ref())).await?;
    for c in tables {
        for statement in schema::drop(c) {
            tx.batch_execute(&statement).await?;
        }
    }
    tx.batch_execute(
        "DELETE FROM _slonbase.collections; DELETE FROM _slonbase.params;
         TRUNCATE _slonbase.events, _slonbase.event_cursor, _slonbase.event_watchers, _slonbase.otps, _slonbase.mfas, _slonbase.history;",
    )
    .await?;
    if manifest
        .tables
        .iter()
        .any(|t| t.schema == "_slonbase" && t.table == "app_migrations")
    {
        tx.batch_execute("DELETE FROM _slonbase.app_migrations")
            .await?;
    }
    // backups made before 2.0 have no assets: the current ones stay
    if manifest
        .tables
        .iter()
        .any(|t| t.schema == "_slonbase" && t.table == "assets")
    {
        tx.batch_execute("DELETE FROM _slonbase.assets").await?;
    }

    let column_list = |columns: &[String]| {
        columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for table in manifest.tables.iter().filter(|t| t.schema == "_slonbase") {
        if !SYSTEM_TABLES.contains(&table.table.as_str()) {
            continue;
        }
        copy_in(
            &tx,
            &format!(
                "COPY _slonbase.{} ({}) FROM STDIN",
                table.table,
                column_list(&table.columns)
            ),
            &table_file(dir, &table.file)?,
        )
        .await
        .with_context(|| format!("failed to restore _slonbase.{}", table.table))?;
    }
    // the restored entries came with their ids: the next one comes after them (a restart, unlike
    // setval, is rolled back with a restore that fails)
    let next: Option<i64> = tx
        .query_one("SELECT max(id) + 1 FROM _slonbase.history", &[])
        .await?
        .get(0);
    if let Some(next) = next {
        tx.batch_execute(&format!(
            "ALTER TABLE _slonbase.history ALTER COLUMN id RESTART WITH {next}"
        ))
        .await?;
    }
    // the restored secrets must open with this installation's key
    for row in tx
        .query("SELECT id, data FROM _slonbase.collections", &[])
        .await?
    {
        let id: String = row.get(0);
        let mut data: serde_json::Value = row.get(1);
        if let Err(err) = crate::secrets::open_collection(&mut data, core.secrets_key(), &id) {
            return Err(Unreadable(format!(
                "The backup can't be restored here: {err}. Restore it with the encryption key it was made with."
            ))
            .into());
        }
    }
    let sealed = tx
        .query(
            "SELECT key, value FROM _slonbase.params WHERE key = ANY($1) OR starts_with(key, $2)",
            &[
                &crate::secrets::SEALED_PARAMS,
                &crate::secrets::SEALED_PREFIX,
            ],
        )
        .await?;
    for row in sealed {
        let param: String = row.get(0);
        if let Err(err) = crate::secrets::from_stored(
            row.get(1),
            core.secrets_key(),
            &param,
            crate::secrets::param_name(&param),
        ) {
            return Err(Unreadable(format!(
                "The backup can't be restored here: {err}. Restore it with the encryption key it was made with."
            ))
            .into());
        }
    }

    let restored = store::load_with(&tx, core.secrets_key()).await?;
    let (views, tables): (Vec<_>, Vec<_>) = restored.all().iter().partition(|c| c.is_view());
    // a view's query becomes SQL as it is: it must pass the check the API applies
    for c in &views {
        if let Err(err) =
            crate::collections::view::check_query(c.view_query.as_deref().unwrap_or_default())
        {
            return Err(Unreadable(format!(
                "The backup holds an invalid view query for {}: {err}",
                c.name
            ))
            .into());
        }
    }
    for c in &tables {
        if let Some(reason) = crate::collections::time_series::unsupported(&tx, c).await? {
            return Err(Unreadable(format!("The backup can't be restored here. {reason}.")).into());
        }
    }
    for c in tables {
        for statement in schema::create(c) {
            tx.batch_execute(&statement).await?;
        }
    }
    for table in manifest.tables.iter().filter(|t| t.schema == "slonbase") {
        if restored.get(&table.table).is_none_or(|c| c.is_view()) {
            continue;
        }
        copy_in(
            &tx,
            &format!(
                "COPY {} ({}) FROM STDIN",
                table_ref(&table.table),
                column_list(&table.columns)
            ),
            &table_file(dir, &table.file)?,
        )
        .await
        .map_err(|err| collection_not_restored(err, &table.table))?;
    }
    // restored records of a time series with no partition yet went to its default one: upkeep
    // moves them to their own partitions. None are dropped for their age here: the backup's
    // records are all restored, and the next scheduled run applies the retention.
    for c in restored.all() {
        crate::collections::time_series::upkeep(&tx, c, false).await?;
    }
    // views once the rows are back: a materialized view runs its query when it is made
    create_views(&tx, views).await?;
    // what makes the restore's files due: committed with the rest, or not at all
    if let Some(id) = pending {
        tx.execute(
            "INSERT INTO _slonbase.params (key, value) VALUES ($1, to_jsonb($2::text))
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&PENDING_PARAM, &id],
        )
        .await?;
    }
    // other instances reload when this commits
    crate::cluster::send(&tx, &crate::cluster::Message::Restored).await?;
    if let Err(err) = tx.commit().await {
        return Err(if crate::records::txtask::commit_outcome_unknown(&err) {
            CommitLost(format!(
                "the connection failed while the restore was being committed, and whether it \
                 was committed is not known ({err})"
            ))
            .into()
        } else {
            err.into()
        });
    }
    Ok(())
}

/// Makes the restored `views`, each after the views it reads: the collections come in the order
/// they were made, and a view's query may have been changed since to read a later one. A view
/// that reads one still to be made waits for it, as PostgreSQL would otherwise resolve the name
/// to a relation of the same name in `public` (the search path has `slonbase` first, but the
/// view isn't there yet). The ones PostgreSQL refuses for a relation that isn't there yet wait
/// until the others are made, as does one that read a `public` relation of the name of a view
/// still to be made (found when every view is tried, as the text can't tell); any other error fails at once. When a round makes none, every
/// view is tried regardless of what it reads (the text of a query can name a column the same as
/// a view), and when that makes none either, the error reported is that of a view reading none
/// of the others left, if there is one: the others only waited for it.
async fn create_views(tx: &Transaction<'_>, mut views: Vec<&Arc<Collection>>) -> Result<()> {
    use tokio_postgres::error::SqlState;
    let unmade = |c: &Collection, e: tokio_postgres::Error| -> anyhow::Error {
        if !about_definition(e.as_db_error().map(|db| db.code().code())) {
            return anyhow::Error::from(e).context(format!("failed to make the {} view", c.name));
        }
        let reason = e
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_else(|| e.to_string());
        Unreadable(format!(
            "The backup's {} view can't be made: {reason}.",
            c.name
        ))
        .into()
    };
    let mut forced = false;
    while !views.is_empty() {
        let before = views.len();
        let mut pending: Vec<Arc<Collection>> = views.iter().map(|c| Arc::clone(c)).collect();
        let mut left = Vec::new();
        let mut waits = Vec::new();
        for c in views {
            if !forced
                && pending
                    .iter()
                    .any(|o| o.id != c.id && store::view_reads(c, &o.name))
            {
                waits.push(None);
                left.push(c);
                continue;
            }
            tx.batch_execute("SAVEPOINT create_view").await?;
            let mut made = Ok(());
            for statement in schema::create(c) {
                if let Err(e) = tx.batch_execute(&statement).await {
                    made = Err(e);
                    break;
                }
            }
            match made {
                Ok(()) if reads_public_instead(tx, c, &pending).await? => {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT create_view")
                        .await?;
                    tx.batch_execute("RELEASE SAVEPOINT create_view").await?;
                    waits.push(None);
                    left.push(c);
                }
                Ok(()) => {
                    tx.batch_execute("RELEASE SAVEPOINT create_view").await?;
                    pending.retain(|o| o.id != c.id);
                }
                Err(e)
                    if matches!(
                        e.code(),
                        Some(&SqlState::UNDEFINED_TABLE | &SqlState::UNDEFINED_OBJECT)
                    ) =>
                {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT create_view")
                        .await?;
                    tx.batch_execute("RELEASE SAVEPOINT create_view").await?;
                    waits.push(Some(e));
                    left.push(c);
                }
                Err(e) => return Err(unmade(c, e)),
            }
        }
        if left.len() == before {
            if !forced {
                forced = true;
                views = left;
                continue;
            }
            let cause = left
                .iter()
                .position(|c| {
                    !left
                        .iter()
                        .any(|o| o.id != c.id && store::view_reads(c, &o.name))
                })
                .unwrap_or(0);
            return Err(match waits.swap_remove(cause) {
                Some(e) => unmade(left[cause], e),
                None => Unreadable(format!(
                    "The backup's {} view can't be made: it reads a relation in public of the \
                     name of a view that is made after it.",
                    left[cause].name
                ))
                .into(),
            });
        }
        forced = false;
        views = left;
    }
    Ok(())
}

/// Whether a failure to make a view (given by the SQLSTATE of the database error, if there is
/// one) is about its definition. A connection failure, a rolled back transaction, a lack of
/// resources, an operator's shutdown or cancel, a system error or an internal one (classes 08,
/// 40, 53, 57, 58 and XX) is not: those are the server's, and no fault of the backup.
fn about_definition(sqlstate: Option<&str>) -> bool {
    sqlstate.is_some_and(|code| {
        !["08", "40", "53", "57", "58", "XX"]
            .iter()
            .any(|class| code.starts_with(class))
    })
}

/// Whether the view `c`, just made, reads a relation in `public` named like one of the views
/// still to be made (`pending`): the search path put `slonbase` first, but the view wasn't
/// there yet. A query that names the `public` one itself is left alone.
async fn reads_public_instead(
    tx: &Transaction<'_>,
    c: &Collection,
    pending: &[Arc<Collection>],
) -> Result<bool> {
    let names: Vec<String> = pending
        .iter()
        .filter(|o| o.id != c.id)
        .filter(|o| {
            let query = c.view_query.as_deref().unwrap_or_default().to_lowercase();
            !query.contains(&format!("public.{}", o.name.to_lowercase()))
                && !query.contains(&format!("public.\"{}\"", o.name.to_lowercase()))
        })
        .map(|o| o.name.clone())
        .collect();
    if names.is_empty() {
        return Ok(false);
    }
    let found = tx
        .query_opt(
            "SELECT 1 FROM pg_depend d \
             JOIN pg_rewrite r ON r.oid = d.objid AND d.classid = 'pg_rewrite'::regclass \
             JOIN pg_class t ON t.oid = d.refobjid AND d.refclassid = 'pg_class'::regclass \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             WHERE r.ev_class = $1::text::regclass AND n.nspname = 'public' \
               AND t.relname = ANY($2) LIMIT 1",
            &[&schema::table_ref(&c.name), &names],
        )
        .await?;
    Ok(found.is_some())
}

/// The start of the names of the folders [`beside`] makes for `what`.
fn beside_prefix(target: &Path, what: &str) -> String {
    let name = target.file_name().and_then(|n| n.to_str());
    format!(".{}-{what}-", name.unwrap_or("storage"))
}

/// A new name next to `target` (on the same file system), for a restore to move files to.
fn beside(target: &Path, what: &str) -> PathBuf {
    let id = crate::ids::random_id(8);
    target.with_file_name(format!("{}{id}", beside_prefix(target, what)))
}

/// Puts the restored files beside the storage directory (same file system), ready to be swapped
/// in: renamed when possible, else copied.
async fn stage_local_files(core: &Core, restored: &Path) -> Result<PathBuf> {
    let target = core.local_storage_path().to_path_buf();
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let staged = beside(&target, "restoring");
    if !tokio::fs::try_exists(restored).await? {
        tokio::fs::create_dir_all(&staged).await?;
        return Ok(staged);
    }
    if tokio::fs::rename(restored, &staged).await.is_err() {
        let (from, to) = (restored.to_path_buf(), staged.clone());
        tokio::task::spawn_blocking(move || copy_dir(&from, &to))
            .await
            .map_err(anyhow::Error::from)??;
    }
    Ok(staged)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            copy_dir(&src, &dst)?;
        } else if entry.file_type()?.is_file() {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// The `_slonbase.params` key a restore's transaction sets to its id, when it has files to swap in.
const PENDING_PARAM: &str = "restore_files_pending";

/// What a restore leaves beside the storage directory before its database part, to be read
/// when the files still have to be swapped in.
#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    /// Told to the restore's transaction, which stores it with the restored data.
    id: String,
    /// The folder with the restored files, beside the storage directory.
    staged: String,
}

/// The file that tells of files to swap in (beside the storage directory, so on the same
/// file system as what it names).
fn pending_marker(target: &Path) -> PathBuf {
    let name = target.file_name().and_then(|n| n.to_str());
    target.with_file_name(format!(".{}-restore-pending", name.unwrap_or("storage")))
}

/// Where the marker is written before it is renamed into place.
fn pending_tmp(marker: &Path) -> PathBuf {
    let mut name = marker.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    marker.with_file_name(name)
}

/// What the marker beside the storage directory says about the staged folders.
#[derive(Debug, PartialEq)]
enum Marked {
    /// There is no marker.
    No,
    /// The folder with the files of a restore that is to be swapped in.
    Folder(String),
    /// There is a marker that can't be read: no staged folder can be attributed, so none is
    /// a leftover.
    Unreadable,
}

/// The staged folder a marker beside `target` names: it holds files that are not leftovers.
/// (Read without the database: whether the restore committed is decided by [`recover_swap`],
/// which removes the marker when it didn't.)
fn staged_by_marker(target: &Path) -> Marked {
    match std::fs::read(pending_marker(target)) {
        Ok(bytes) => match serde_json::from_slice::<Pending>(&bytes) {
            Ok(pending) => Marked::Folder(pending.staged),
            Err(_) => Marked::Unreadable,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Marked::No,
        Err(_) => Marked::Unreadable,
    }
}

/// Writes the marker for the files `staged` and returns the id it holds.
async fn write_pending(core: &Core, staged: &Path) -> Result<String> {
    let marker = pending_marker(core.local_storage_path());
    let pending = Pending {
        id: crate::ids::random_id(16),
        staged: staged
            .file_name()
            .and_then(|n| n.to_str())
            .context("the staged files have no name")?
            .to_string(),
    };
    let written = pending_tmp(&marker);
    let bytes = serde_json::to_vec(&pending)?;
    // on disk before the restore commits: after a power loss the marker must not be empty or
    // missing while the database holds the restore
    {
        let mut file = tokio::fs::File::create(&written).await?;
        file.write_all(&bytes).await?;
        file.sync_all().await?;
    }
    tokio::fs::rename(&written, &marker)
        .await
        .context("failed to write the restore's marker")?;
    #[cfg(unix)]
    if let Some(parent) = marker.parent() {
        // (best effort: the name is only durable once its directory is)
        if let Ok(dir) = tokio::fs::File::open(parent).await {
            let _ = dir.sync_all().await;
        }
    }
    Ok(pending.id)
}

/// A restore's files are in place: its marker and its mark in the database go.
async fn finish_pending(core: &Core) {
    let _ = tokio::fs::remove_file(pending_marker(core.local_storage_path())).await;
    match core.db().get().await {
        Ok(client) => {
            let _ = client
                .execute(
                    "DELETE FROM _slonbase.params WHERE key = $1",
                    &[&PENDING_PARAM],
                )
                .await;
        }
        Err(err) => tracing::debug!(error = %err, "failed to clear the restore's mark"),
    }
}

/// What [`recover_swap`] found.
enum Recovery {
    /// No restore was waiting for its files, or the one that was never committed.
    Nothing,
    /// A committed restore's files are in place.
    Finished,
    /// A committed restore whose staged files are not there: it was cleared, as the swap may
    /// have been made before.
    FilesMissing,
    /// The marker and the staged files are kept for the next run.
    Unknown,
}

/// Finishes a restore that stopped between the commit of its database part and the swap of its
/// files (the process ended, or the swap failed): the database holds the restored data and the
/// storage directory the old files. Only with the backup lock held, so no restore is under way.
/// A marker the database doesn't know (the restore never committed) is removed with its files.
async fn recover_swap(core: &Core) -> Recovery {
    let target = core.local_storage_path();
    let marker = pending_marker(target);
    let _ = tokio::fs::remove_file(pending_tmp(&marker)).await;
    let bytes = match tokio::fs::read(&marker).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Recovery::Nothing,
        Err(err) => {
            unreadable_marker(&marker, &err.to_string());
            return Recovery::Unknown;
        }
    };
    let Ok(pending) = serde_json::from_slice::<Pending>(&bytes) else {
        unreadable_marker(&marker, "its content is not a restore marker");
        return Recovery::Unknown;
    };
    let committed = async {
        let mut client = core
            .db()
            .get()
            .await
            .map_err(crate::db::describe_pool_error)?;
        // the restore holds the schema lock until its transaction ends: waiting for it means a
        // COMMIT that is still under way is not taken for one that didn't happen
        let tx = client.transaction().await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
            .await?;
        let row = tx
            .query_opt(
                "SELECT value #>> '{}' FROM _slonbase.params WHERE key = $1",
                &[&PENDING_PARAM],
            )
            .await?;
        anyhow::Ok(row.and_then(|r| r.get::<_, Option<String>>(0)) == Some(pending.id.clone()))
    }
    .await;
    let staged = target.with_file_name(&pending.staged);
    match committed {
        // (the database can't be asked: the marker and the staged files wait for the next run)
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "failed to check whether a restore was interrupted; its files are kept"
            );
            Recovery::Unknown
        }
        Ok(true) => {
            let there = match tokio::fs::try_exists(&staged).await {
                Ok(there) => there,
                Err(err) => {
                    tracing::error!(error = %err, staged = %staged.display(), "failed to look for the files of an interrupted restore; they are kept");
                    return Recovery::Unknown;
                }
            };
            let mut recovery = Recovery::Finished;
            if there {
                match swap_dirs(target, &staged).await {
                    Ok(()) => {
                        tracing::warn!(
                            "finished a restore that was interrupted before its files were swapped in"
                        );
                        note_old_files(target).await;
                    }
                    // (kept, with the marker: the next run tries again)
                    Err(err) => {
                        tracing::error!(
                            error = %format!("{err:#}"),
                            staged = %staged.display(),
                            "failed to finish an interrupted restore: the database is restored and its files wait in the staged folder"
                        );
                        return Recovery::Unknown;
                    }
                }
            } else {
                // Cleared nonetheless, so this is said once and not at every start: either the
                // swap was done and the process ended before the marker was removed (nothing is
                // missing), or the files are gone (the storage holds the files from before the
                // restore). The two can't be told apart.
                tracing::error!(
                    restore = %pending.id,
                    staged = %staged.display(),
                    "the files of an interrupted restore are not there: if the swap had not been done, the storage holds the files from before the restore"
                );
                note_old_files(target).await;
                recovery = Recovery::FilesMissing;
            }
            finish_pending(core).await;
            recovery
        }
        Ok(false) => {
            let _ = tokio::fs::remove_dir_all(&staged).await;
            let _ = tokio::fs::remove_file(&marker).await;
            Recovery::Nothing
        }
    }
}

/// A marker that can't be read is left as it is, with the staged folders: nothing says whose
/// they are. Said once for each start, not at every backup.
fn unreadable_marker(marker: &Path, why: &str) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::error!(
            path = %marker.display(),
            why,
            "the marker of an interrupted restore can't be read, so its files are kept as they are: inspect the marker and the .storage-restoring-* folders beside the storage directory, and remove the marker when they are not needed"
        );
    }
}

/// Says what is left of the old files after a swap that was finished late: a crash between the
/// swap's two renames leaves them in a `before-restore` folder, which nothing removes.
async fn note_old_files(target: &Path) {
    let Some(parent) = target.parent() else {
        return;
    };
    let prefix = beside_prefix(target, "before-restore");
    for (path, name) in folders(parent).await {
        if name.starts_with(&prefix) {
            tracing::warn!(path = %path.display(), "the files from before the restore are kept here; remove the folder when they are not needed");
        }
    }
}

/// Finishes an interrupted restore when the server starts, before it serves (what a request or
/// job writes meanwhile would go to the directory that is swapped out). With the backup lock;
/// when another instance holds it, that restore is under way and finishes itself.
pub(crate) async fn recover_at_start(core: &Core) {
    if !tokio::fs::try_exists(pending_marker(core.local_storage_path()))
        .await
        .unwrap_or(false)
    {
        return;
    }
    match lock(core).await {
        Ok(locks) => {
            let _ = recover_swap(core).await;
            locks.release().await;
        }
        Err(BackupError::Busy) => {}
        Err(err) => {
            tracing::warn!(error = %err, "failed to lock for finishing an interrupted restore")
        }
    }
}

async fn swap_in_local_files(core: &Core, restored: &Path) -> Result<()> {
    swap_dirs(core.local_storage_path(), restored).await
}

/// Replaces `target` with `restored` (same file system); if that fails the old directory is put
/// back, so a failed restore never leaves the installation without its files.
async fn swap_dirs(target: &Path, restored: &Path) -> Result<()> {
    let target = target.to_path_buf();
    let old = beside(&target, "before-restore");
    let had_files = tokio::fs::try_exists(&target).await?;
    if had_files {
        tokio::fs::rename(&target, &old)
            .await
            .with_context(|| format!("failed to move {}", target.display()))?;
    }
    if let Err(err) = tokio::fs::rename(restored, &target).await {
        // e.g. another file system: put the old files back
        if had_files {
            let _ = tokio::fs::rename(&old, &target).await;
        }
        return Err(err).context("failed to move the restored files into place");
    }
    if had_files {
        let _ = tokio::fs::remove_dir_all(&old).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// automatic backups

/// Seconds to wait before each retry of a failed automatic backup.
const RETRY_PAUSES: [u64; 3] = [60, 300, 900];

/// The queue's kind for the automatic backup.
pub const QUEUE_KIND: &str = "backup.auto";

/// Queues the automatic backup if the `backups.cron` schedule fires this minute: once for the
/// minute, whichever instance notices first.
pub async fn run_scheduled(core: &Arc<Core>) {
    let settings = core.settings();
    let Some(schedule) = crate::cron::Schedule::parse(&settings.backups.cron) else {
        return;
    };
    let now = chrono::Utc::now();
    if !schedule.matches(&now, settings.timezone()) {
        return;
    }
    let minute = now.format("%Y-%m-%dT%H:%M").to_string();
    let queued = crate::queue::enqueue(
        core,
        crate::queue::NewJob {
            kind: QUEUE_KIND,
            reference: "auto",
            payload: json!({}),
            dedupe: Some(&format!("backup:auto:{minute}")),
            max_attempts: 1 + RETRY_PAUSES.len() as i32,
        },
    )
    .await;
    if let Err(err) = queued {
        tracing::warn!(error = %format!("{err:#}"), "failed to schedule the automatic backup");
    }
}

/// How long to wait after failed attempt number `attempt` (from 1).
fn retry_pause(attempt: i32) -> std::time::Duration {
    let n = (attempt.max(1) as usize - 1).min(RETRY_PAUSES.len() - 1);
    std::time::Duration::from_secs(RETRY_PAUSES[n])
}

/// Tells the queue what runs the automatic backup. A failure would otherwise wait for the next
/// scheduled time (a day, say): it is tried again a few times with growing pauses, each try a
/// run of its own in the history.
pub(crate) fn register_jobs(handlers: &mut crate::queue::Handlers) {
    handlers.register(QUEUE_KIND, |core, job| async move {
        let trigger = if job.attempt <= 1 {
            "schedule"
        } else {
            "retry"
        };
        run_auto_backup_recorded(&core, trigger)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "the automatic backup failed");
                crate::services::Failure::transient(err.to_string()).after(retry_pause(job.attempt))
            })
    });
}

/// What the history keeps of a backup: its name, size and whether it's encrypted.
async fn backup_meta(core: &Core, name: &str) -> Value {
    let target = storage(core);
    let size = target.size(name).await.ok().flatten();
    let kind = encryption_in(&target, name).await.ok();
    json!({
        "key": name,
        "size": size,
        "encrypted": kind.map(|k| k.is_some()),
        "encryption": kind.map(encryption_name),
    })
}

/// `none`, `passphrase` or `recipient` (encrypted for an offline key).
fn encryption_name(kind: Option<crate::backup_crypt::Kind>) -> &'static str {
    match kind {
        None => "none",
        Some(crate::backup_crypt::Kind::Passphrase) => "passphrase",
        Some(crate::backup_crypt::Kind::Recipient) => "recipient",
    }
}

/// How a stored backup is encrypted, from its first bytes.
async fn encryption_in(
    target: &crate::storage::Storage,
    key: &str,
) -> anyhow::Result<Option<crate::backup_crypt::Kind>> {
    use futures_util::StreamExt;
    let len = crate::backup_crypt::KIND_PREFIX;
    let Some(mut object) = target.open_range(key, 0, len as u64 - 1).await? else {
        return Ok(None);
    };
    let mut start = Vec::with_capacity(len);
    while let Some(chunk) = object.stream.next().await {
        start.extend_from_slice(&chunk?);
        if start.len() >= len {
            break;
        }
    }
    Ok(crate::backup_crypt::kind(&start))
}

/// [`run_auto_backup`], recorded in the jobs' history.
pub async fn run_auto_backup_recorded(core: &Arc<Core>, trigger: &str) -> Result<(), BackupError> {
    let run = crate::jobs::start(core, crate::jobs::BACKUP, "auto", trigger).await;
    match run_auto_backup(core).await {
        Ok(name) => {
            run.finish(Ok(backup_meta(core, &name).await)).await;
            Ok(())
        }
        Err(err) => {
            run.finish(Err(err.to_string())).await;
            Err(err)
        }
    }
}

/// Creates an automatic backup and deletes the oldest beyond `backups.cronMaxKeep`.
/// Returns its name.
pub async fn run_auto_backup(core: &Arc<Core>) -> Result<String, BackupError> {
    let name = format!(
        "{AUTO_PREFIX}{}.zip",
        chrono::Utc::now().format("%Y%m%d%H%M%S")
    );
    create(core, &name).await?;
    // (the backup is made: failing to remove old ones neither fails it nor makes it again)
    if let Err(err) = prune_automatic(core).await {
        tracing::warn!(error = %err, "failed to remove old automatic backups");
    }
    Ok(name)
}

/// Deletes the oldest automatic backups beyond `backups.cronMaxKeep` (manual backups are never
/// counted or deleted). Runs after each automatic backup, and when the number is changed.
pub(crate) async fn prune_automatic(core: &Core) -> Result<(), BackupError> {
    let keep = core.settings().backups.cron_max_keep.max(1) as usize;
    let target = storage(core);
    let mut auto: Vec<(String, u64, String)> = target
        .list_root()
        .await?
        .into_iter()
        .filter(|(key, _, _)| key.starts_with(AUTO_PREFIX))
        .collect();
    // names carry the creation time
    auto.sort_by(|a, b| b.0.cmp(&a.0));
    for (key, _, _) in auto.into_iter().skip(keep) {
        if let Err(err) = target.delete(&key).await {
            tracing::warn!(backup = %key, error = %format!("{err:#}"), "failed to delete an old automatic backup");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// the API (superusers)

/// `GET /api/backups`
pub async fn list(State(app): State<Arc<App>>, auth: RequestAuth) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let mut items: Vec<(String, u64, String)> = storage(&core)
        .list_root()
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .filter(|(key, _, _)| valid_name(key))
        .collect();
    items.sort_by(|a, b| b.2.cmp(&a.2));
    // whether each is encrypted: its first bytes, read a few at a time
    let target = storage(&core);
    let mut flags = Vec::with_capacity(items.len());
    for chunk in items.chunks(8) {
        let checks = chunk.iter().map(|(key, _, _)| encryption_in(&target, key));
        flags.extend(
            futures_util::future::join_all(checks)
                .await
                .into_iter()
                .map(Result::ok),
        );
    }
    Ok(Json(Value::Array(
        items
            .into_iter()
            .zip(flags)
            .map(|((key, size, modified), kind)| {
                let auto = key.starts_with(AUTO_PREFIX);
                json!({
                    "key": key,
                    "size": size,
                    "modified": modified,
                    "encrypted": kind.map(|k| k.is_some()),
                    "encryption": kind.map(encryption_name),
                    "auto": auto,
                })
            })
            .collect(),
    )))
}

/// `POST /api/backups` (`{"name"}`, optional)
pub async fn create_handler(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let name = match body.get("name").and_then(Value::as_str).unwrap_or_default() {
        "" => format!(
            "slonbase_backup_{}.zip",
            chrono::Utc::now().format("%Y%m%d%H%M%S")
        ),
        name => {
            if !valid_name(name) {
                let mut errors = crate::validation::Errors::new();
                errors.invalid(
                    "name",
                    "Must be a .zip name with only lowercase letters, digits, _ and -.",
                );
                return Err(ApiError::invalid_data(
                    "An error occurred while validating the submitted data.",
                    &errors,
                ));
            }
            name.to_string()
        }
    };
    let run = crate::jobs::start(&core, crate::jobs::BACKUP, "manual", "manual").await;
    match create(&core, &name).await {
        Ok(()) => run.finish(Ok(backup_meta(&core, &name).await)).await,
        Err(err) => {
            run.finish(Err(err.to_string())).await;
            return Err(err.into());
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/backups/upload` (multipart, `file`): adds a backup created elsewhere.
pub async fn upload(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let tmp = TempDir::new(&core, UPLOAD_PREFIX)
        .await
        .map_err(ApiError::internal)?;
    let path = tmp.0.join("upload.zip");
    let mut name = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| crate::records::files::body_error(&e, format!("Invalid upload: {e}.")))?
    {
        if field.name() != Some("file") {
            continue;
        }
        name = field.file_name().map(str::to_string);
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| crate::records::files::body_error(&e, format!("Invalid upload: {e}.")))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
        }
        file.flush()
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
    }
    let name = name.filter(|n| valid_name(n)).ok_or_else(|| {
        let mut errors = crate::validation::Errors::new();
        errors.invalid(
            "file",
            "Must be a .zip file with only lowercase letters, digits, _ and - in its name.",
        );
        ApiError::invalid_data("Failed to upload the backup.", &errors)
    })?;
    let kind = crate::backup_crypt::file_kind(&path).map_err(ApiError::internal)?;
    if kind.is_none() && core.backup_sealer.is_none() && core.backup_encryption_required {
        return Err(ApiError::bad_request(UNENCRYPTED_REFUSED));
    }
    // one encrypted for an offline key can't be opened here: it's checked when restored
    if kind == Some(crate::backup_crypt::Kind::Recipient) {
        let file = path.clone();
        let whole =
            tokio::task::spawn_blocking(move || crate::backup_crypt::recipient_envelope(&file))
                .await
                .map_err(|e| ApiError::internal(e.into()))?
                .map_err(ApiError::internal)?;
        if !whole {
            return Err(ApiError::bad_request(
                "The backup is damaged or incomplete: it isn't a whole encrypted backup.",
            ));
        }
    } else {
        let archive = opened(&core, &path, None).await?;
        tokio::task::spawn_blocking(move || read_manifest(&archive))
            .await
            .map_err(|e| ApiError::internal(e.into()))??;
    }
    // kept as uploaded when it's encrypted, else encrypted like new backups (with a key)
    let path = if kind.is_some() {
        path
    } else {
        sealed(&core, &path).await.map_err(ApiError::internal)?
    };
    let target = storage(&core);
    if target.exists(&name).await.map_err(ApiError::internal)? {
        return Err(ApiError::bad_request(format!(
            "A backup named {name:?} already exists."
        )));
    }
    target
        .put_file(&name, &path)
        .await
        .map_err(ApiError::internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `GET /api/backups/{key}?token=` (a superuser's file token, see `POST /api/files/token`)
pub async fn download(
    State(app): State<Arc<App>>,
    UrlPath(key): UrlPath<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    client_ip: Option<axum::Extension<crate::guard::ClientIp>>,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let denied = || ApiError::forbidden("Insufficient permissions to access the resource.");
    let token = query.get("token").map(String::as_str).unwrap_or_default();
    let auth = try_authenticate_as(&core, token, TokenType::File).await?;
    let ip = client_ip.and_then(|e| e.0.0);
    if !auth.is_superuser()
        || !crate::guard::superuser_ip_allowed(&core.settings().superuser_ips, ip)
    {
        return Err(denied());
    }
    // the whole installation, signing secrets included: owners (the guard doesn't see file tokens)
    let id = auth.superuser.as_ref().map(|s| s.id()).unwrap_or_default();
    if crate::roles::role_of(&core, id) < crate::roles::Role::Owner {
        return Err(denied());
    }
    if !valid_name(&key) {
        return Err(ApiError::not_found());
    }
    let object = storage(&core)
        .open(&key)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(ApiError::not_found)?;
    let mut headers = vec![
        (header::CONTENT_TYPE, "application/zip".to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename={key:?}"),
        ),
        (header::CACHE_CONTROL, "private, no-store".to_string()),
    ];
    // (a storage that didn't say how long the file is gets no length, not a length of 0)
    if let Some(size) = object.size {
        headers.push((header::CONTENT_LENGTH, size.to_string()));
    }
    let mut response = Body::from_stream(object.stream).into_response();
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
    Ok(response)
}

/// `DELETE /api/backups/{key}`
pub async fn delete(
    State(app): State<Arc<App>>,
    UrlPath(key): UrlPath<String>,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    if !valid_name(&key) {
        return Err(ApiError::not_found());
    }
    let target = storage(&core);
    if !target.exists(&key).await.map_err(ApiError::internal)? {
        return Err(ApiError::not_found());
    }
    target.delete(&key).await.map_err(ApiError::internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/backups/{key}/restore`
pub async fn restore_handler(
    State(app): State<Arc<App>>,
    UrlPath(key): UrlPath<String>,
    auth: RequestAuth,
    body: bytes::Bytes,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // the body may hold an identity: copied into memory that's cleared, and dropped before
    // the restore runs
    let body = zeroize::Zeroizing::new(Vec::from(body));
    let identity = restore_identity(&body)?;
    drop(body);
    restore_with(&core, &key, identity).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The optional `{"identity"}` of a restore: the identity file's text, for a backup encrypted
/// for an offline key. It's used for this restore only, and never stored.
fn restore_identity(body: &[u8]) -> Result<RestoreIdentity, ApiError> {
    // no body, `null` or `""`, as a client with nothing to send may send: no identity
    if matches!(body.trim_ascii(), b"" | b"null" | b"\"\"") {
        return Ok(None);
    }
    #[derive(serde::Deserialize)]
    struct Body {
        #[serde(default)]
        identity: Option<String>,
    }
    // only an object (serde would take an array for a struct too), whose identity is text or
    // null; other fields are ignored
    let invalid =
        || ApiError::bad_request("The body must be a JSON object with an optional identity text.");
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid());
    }
    let body: Body = serde_json::from_slice(body).map_err(|_| invalid())?;
    let Some(text) = body.identity.map(zeroize::Zeroizing::new) else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    let identity = crate::backup_crypt::Identity::parse(&text).map_err(|e| {
        let mut errors = crate::validation::Errors::new();
        errors.invalid("identity", capitalized(&format!("{e:#}")));
        ApiError::invalid_data("Invalid identity file.", &errors)
    })?;
    Ok(Some(Arc::new(identity)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_a_marker_names_is_not_a_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        assert_eq!(staged_by_marker(&storage), Marked::No);
        std::fs::write(
            pending_marker(&storage),
            r#"{"id":"x","staged":".storage-restoring-abc"}"#,
        )
        .unwrap();
        assert_eq!(
            staged_by_marker(&storage),
            Marked::Folder(".storage-restoring-abc".into())
        );
        std::fs::write(pending_marker(&storage), "{ torn").unwrap();
        assert_eq!(staged_by_marker(&storage), Marked::Unreadable);
        assert_eq!(
            pending_tmp(&pending_marker(&dir.path().join("my.data"))),
            dir.path().join(".my.data-restore-pending.tmp")
        );
    }

    #[test]
    fn only_definition_errors_make_a_backup_unreadable() {
        assert!(about_definition(Some("42P01")));
        assert!(about_definition(Some("42703")));
        assert!(about_definition(Some("22012")));
        // out of resources, an administrator's shutdown, no database error (a lost connection)
        for operational in [
            Some("08006"),
            Some("40P01"),
            Some("53200"),
            Some("57P01"),
            Some("57014"),
            Some("58030"),
            Some("XX000"),
            None,
        ] {
            assert!(!about_definition(operational), "{operational:?}");
        }
    }

    #[test]
    fn names() {
        for ok in ["a.zip", "slonbase_backup_20261013.zip", "my-backup_2.zip"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".zip",
            "a.tar",
            "A.zip",
            "a b.zip",
            "../a.zip",
            "a/b.zip",
            "@auto.zip",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn restore_bodies() {
        for none in [
            &b""[..],
            b"  ",
            b"null",
            br#" "" "#,
            b"{}",
            br#"{"identity":null}"#,
            br#"{"identity":""}"#,
        ] {
            assert!(restore_identity(none).unwrap().is_none());
        }
        for bad in [
            &br#""SLONBASE-IDENTITY-1-x""#[..],
            b"[]",
            br#"{"identity":123}"#,
            b"not json",
        ] {
            assert!(restore_identity(bad).is_err());
        }
        assert!(restore_identity(br#"{"identity":"SLONBASE-IDENTITY-1-x"}"#).is_err());
    }
}

#[cfg(test)]
mod extract_tests {
    use super::*;

    fn zip_with(dir: &Path, entries: &[(&str, usize)]) -> std::path::PathBuf {
        use std::io::Write;
        let path = dir.join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, size) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(&vec![0u8; *size]).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    #[test]
    fn extraction_stays_inside_its_directory() {
        let base = std::env::temp_dir().join(format!("slonbase-slip-{}", crate::ids::random_id(8)));
        for bad in [
            "../evil.txt",
            "db/../../evil.txt",
            "/tmp/slonbase-abs-evil.txt",
            "storage/../../evil.txt",
        ] {
            let work = base.join("work");
            std::fs::create_dir_all(&work).unwrap();
            let zip = zip_with(&base, &[(bad, 4)]);
            let out = work.join("out");
            std::fs::create_dir_all(&out).unwrap();
            // refused, or skipped (an absolute name outside db/ and storage/): never written
            let result = extract_within(&zip, &out, 1 << 20, 100, kept);
            if bad.contains("..") {
                assert!(result.is_err(), "{bad} was accepted");
            }
            assert!(!base.join("evil.txt").exists() && !work.join("evil.txt").exists());
            assert!(!std::path::Path::new("/tmp/slonbase-abs-evil.txt").exists());
        }
        // a symlink entry is written as a plain file holding the target, never as a link
        {
            use std::io::Write;
            let path = base.join("link.zip");
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            zip.add_symlink(
                "storage/link",
                "/etc/passwd",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.start_file("db/x", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"x").unwrap();
            zip.finish().unwrap();
            let out = base.join("linkout");
            std::fs::create_dir_all(&out).unwrap();
            extract_within(&path, &out, 1 << 20, 100, kept).unwrap();
            let meta = std::fs::symlink_metadata(out.join("storage/link")).unwrap();
            assert!(!meta.file_type().is_symlink(), "a symlink was created");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_failed_automatic_backup_waits_longer_before_each_retry() {
        let secs = |attempt| retry_pause(attempt).as_secs();
        assert_eq!([secs(1), secs(2), secs(3)], [60, 300, 900]);
        // (never asked for: the last attempt isn't retried)
        assert_eq!(secs(9), 900);
    }

    #[tokio::test]
    async fn a_failed_swap_keeps_the_old_files() {
        let dir = std::env::temp_dir().join(format!("slonbase-swap-{}", crate::ids::random_id(8)));
        let (target, good, missing) = (dir.join("storage"), dir.join("new"), dir.join("nope"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("new.txt"), "new").unwrap();
        // the restored directory is gone (a failed rename): the old files must stay
        assert!(swap_dirs(&target, &missing).await.is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("old.txt")).unwrap(),
            "old"
        );
        // and the normal case swaps them
        swap_dirs(&target, &good).await.unwrap();
        assert!(target.join("new.txt").exists() && !target.join("old.txt").exists());
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "no stray directories");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_stops_at_its_budget() {
        let dir = tempfile::tempdir().unwrap();
        // 4 MB of zeros compresses to a few KB: the archive is small, its content isn't
        let archive = zip_with(dir.path(), &[("db/a", 4 << 20)]);
        let out = dir.path().join("out");
        assert!(extract_within(&archive, &out, 1 << 20, 10, kept).is_err());
        let out = dir.path().join("out2");
        extract_within(&archive, &out, 8 << 20, 10, kept).unwrap();
        assert_eq!(std::fs::metadata(out.join("db/a")).unwrap().len(), 4 << 20);
        // and the number of entries is limited
        let many = zip_with(dir.path(), &[("db/a", 1), ("db/b", 1), ("db/c", 1)]);
        assert!(extract_within(&many, &dir.path().join("out3"), u64::MAX, 2, kept).is_err());
    }
}
