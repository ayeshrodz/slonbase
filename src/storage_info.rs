//! `GET /api/settings/storage` (superusers): where uploaded files are kept, how much room is
//! left there, and how much they take; `POST /api/settings/storage/clear-thumbs` deletes the
//! generated thumbnails (they're made again when asked for).
//!
//! The usage is measured by walking the storage directory in the background, never on the
//! request's time. A directory is measured again shortly (a couple of seconds) after a file was
//! written or deleted through this server, so the figures follow uploads; files changed by other
//! means (a restore, a copy by hand) are noticed within a minute. Each project has its own
//! storage directory and so its own figures.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};

use crate::app::App;
use crate::auth::RequestAuth;
use crate::error::ApiError;
use crate::storage::Storage;

/// The longest a measurement is kept when nothing was written through this server meanwhile.
const USAGE_TTL: Duration = Duration::from_secs(60);
/// The shortest time between two measurements after writes (a walk is not free on a large
/// directory).
const USAGE_SETTLE: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
struct Usage {
    files: u64,
    bytes: u64,
    thumb_files: u64,
    thumb_bytes: u64,
    /// Files per collection directory (its id), largest first when reported.
    collections: HashMap<String, (u64, u64)>,
    measured: Option<chrono::DateTime<chrono::Utc>>,
}

enum Slot {
    /// Being measured, with the last numbers meanwhile.
    Measuring(Option<Usage>),
    /// Measured at this time, when the storage had seen this many changes.
    Done(Instant, (u64, u64), Usage),
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Slot>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Slot>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Thumbnails are stored as `{collection}/{record}/thumbs_{file}/…` (see [`crate::records::files`]):
/// only a directory inside a record's, this deep, holds them. Collection and record ids can be
/// chosen by clients, so a name higher up may begin with `thumbs_` too.
fn is_thumbs_dir(depth: usize, name: &str) -> bool {
    depth == 3 && name.starts_with("thumbs_")
}

/// The usage of `dir`, which is `depth` directories below the storage's.
fn walk(root: &Path, depth: usize, skip: &[PathBuf]) -> Usage {
    let mut usage = Usage::default();
    let mut stack = vec![(root.to_path_buf(), depth, None::<String>, false)];
    while let Some((dir, depth, collection, thumbs)) = stack.pop() {
        // (a directory kept inside the storage's, like the backups', isn't uploads)
        if skip.iter().any(|s| s == &dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if meta.is_dir() {
                let collection = collection.clone().or_else(|| Some(name.clone()));
                stack.push((
                    entry.path(),
                    depth + 1,
                    collection,
                    thumbs || is_thumbs_dir(depth + 1, &name),
                ));
            } else if meta.is_file() {
                let size = meta.len();
                usage.files += 1;
                usage.bytes += size;
                if thumbs {
                    usage.thumb_files += 1;
                    usage.thumb_bytes += size;
                }
                if let Some(c) = &collection {
                    let e = usage.collections.entry(c.clone()).or_default();
                    e.0 += 1;
                    e.1 += size;
                }
            }
        }
    }
    usage.measured = Some(chrono::Utc::now());
    usage
}

/// The last measured usage of `root`, measuring it again in the background when it's old.
fn usage(root: &Path, changes: (u64, u64), skip: Vec<PathBuf>, refresh: bool) -> Option<Usage> {
    let mut map = cache().lock().expect("usage lock");
    let stale = match map.get(root) {
        Some(Slot::Measuring(_)) => false,
        Some(Slot::Done(at, seen, _)) => {
            refresh || at.elapsed() > USAGE_TTL || (*seen != changes && at.elapsed() > USAGE_SETTLE)
        }
        None => true,
    };
    let current = match map.get(root) {
        Some(Slot::Done(_, _, u)) => Some(u.clone()),
        Some(Slot::Measuring(last)) => last.clone(),
        None => None,
    };
    if stale {
        map.insert(root.to_path_buf(), Slot::Measuring(current.clone()));
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let measured = walk(&root, 0, &skip);
            let mut map = cache().lock().expect("usage lock");
            map.insert(root, Slot::Done(Instant::now(), changes, measured));
        });
    }
    current
}

/// Free and total bytes of the file system holding `path`.
#[cfg(unix)]
pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `stat` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let block = stat.f_frsize as u64;
    Some((stat.f_bavail as u64 * block, stat.f_blocks as u64 * block))
}

#[cfg(not(unix))]
pub(crate) fn disk_space(_: &Path) -> Option<(u64, u64)> {
    None
}

/// The backups directory, which isn't uploads when it is kept inside the storage directory.
fn backup_skips(core: &crate::core::Core) -> Vec<PathBuf> {
    vec![
        crate::fsutil::canonicalize(&core.backups_dir).unwrap_or_else(|_| core.backups_dir.clone()),
        core.backups_dir.clone(),
    ]
}

/// `GET /api/settings/storage` (`?refresh=1` measures the usage again)
pub async fn info(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let storage = core.storage();
    let local = core.local_storage_path().to_path_buf();
    let names: HashMap<String, String> = core
        .registry()
        .all()
        .iter()
        .map(|c| (c.id.clone(), c.name.clone()))
        .collect();
    let (kind, path) = match storage.as_ref() {
        Storage::Local(l) => ("local", Some(l.root().to_path_buf())),
        Storage::S3(_) => ("s3", None),
        Storage::Unavailable(_) => ("unavailable", None),
    };
    let absolute = |p: &Path| crate::fsutil::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let changes = match storage.as_ref() {
        Storage::Local(l) => l.changes(),
        _ => (0, 0),
    };
    let skip = backup_skips(&core);
    let measured = path.as_deref().and_then(|p| {
        usage(
            &absolute(p),
            changes,
            skip,
            q.get("refresh").is_some_and(|v| v == "1" || v == "true"),
        )
    });
    // the nearest directory that exists (storage directories are made with the first upload)
    let space = path
        .as_deref()
        .or(Some(local.as_path()))
        .and_then(|p| p.ancestors().find(|a| a.exists()).map(Path::to_path_buf))
        .and_then(|p| disk_space(&p));
    let usage_json = measured.map(|u| {
        let mut by_collection: Vec<(String, u64, u64)> = u
            .collections
            .iter()
            .map(|(id, (files, bytes))| (id.clone(), *files, *bytes))
            .collect();
        by_collection.sort_by_key(|c| std::cmp::Reverse(c.2));
        json!({
            "files": u.files,
            "bytes": u.bytes,
            "thumbFiles": u.thumb_files,
            "thumbBytes": u.thumb_bytes,
            "measured": u.measured.map(|m| crate::datetime::format(&m)),
            "collections": by_collection.into_iter().take(20).map(|(id, files, bytes)| json!({
                "id": id,
                "name": names.get(&id),
                "files": files,
                "bytes": bytes,
            })).collect::<Vec<_>>(),
        })
    });
    Ok(Json(json!({
        "kind": kind,
        "description": storage.describe(),
        "path": path.as_deref().map(absolute).map(|p| p.display().to_string()),
        "localPath": absolute(&local).display().to_string(),
        "disk": space.map(|(free, total)| json!({ "free": free, "total": total })),
        "usage": usage_json,
        "measuring": usage_json_pending(path.as_deref().map(absolute).as_deref()),
    })))
}

fn usage_json_pending(path: Option<&Path>) -> bool {
    path.is_some_and(|p| {
        matches!(
            cache().lock().expect("usage lock").get(p),
            Some(Slot::Measuring(_))
        )
    })
}

/// `POST /api/settings/storage/clear-thumbs`: deletes the generated thumbnails (local storage).
pub async fn clear_thumbs(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let storage = core.storage();
    let Storage::Local(local) = storage.as_ref() else {
        return Err(ApiError::bad_request(
            "Thumbnails can only be cleared from local storage here.",
        ));
    };
    let root = local.root().to_path_buf();
    let (dirs, bytes) = tokio::task::spawn_blocking(move || {
        let mut removed = (0u64, 0u64);
        let mut stack = vec![(root.clone(), 0)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_dir() {
                    continue;
                }
                if is_thumbs_dir(depth + 1, &entry.file_name().to_string_lossy()) {
                    let size = walk(&path, depth + 1, &[]).bytes;
                    if std::fs::remove_dir_all(&path).is_ok() {
                        removed.0 += 1;
                        removed.1 += size;
                    }
                } else if depth + 1 < 3 {
                    stack.push((path, depth + 1));
                }
            }
        }
        removed
    })
    .await
    .map_err(|e| ApiError::internal(e.into()))?;
    // the walk of a measurement already running may have counted what was just deleted: moving
    // the counter makes its result count as out of date, so the next request measures again
    local.changed();
    usage(
        &crate::fsutil::canonicalize(local.root()).unwrap_or_else(|_| local.root().to_path_buf()),
        local.changes(),
        backup_skips(&core),
        true,
    );
    tracing::info!(
        directories = dirs,
        bytes,
        "cleared the generated thumbnails"
    );
    Ok(Json(json!({ "directories": dirs, "bytes": bytes })))
}
