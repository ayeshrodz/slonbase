//! The native functions behind the prelude's `$app`, `$http`, `$security`, `$os` and
//! `require` (called as `__native_call(name, argsJson)`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{Shared, envelope, inside};
use crate::auth::AuthRecord;
use crate::collections::api::to_json as collection_json;
use crate::collections::model::{Collection, FIELD_PASSWORD};
use crate::core::Core;
use crate::error::ApiError;
use crate::records::files::Upload;

thread_local! {
    /// The files of the job running on this thread, by token: the request's uploads and
    /// those made with `$filesystem.fileFromBytes()`.
    static UPLOADS: std::cell::RefCell<std::collections::HashMap<String, Upload>> =
        Default::default();
}

/// Sets the files of the job about to run on this thread (and drops the previous ones).
pub(super) fn set_uploads(uploads: Vec<(String, Upload)>) {
    UPLOADS.with(|u| *u.borrow_mut() = uploads.into_iter().collect());
}

/// Largest file made with `$filesystem.fileFromBytes()`.
const MAX_FILE_BYTES: usize = 32 << 20;

/// `$filesystem.fileFromBytes(data, name)`: `data` is a string or an array of bytes.
fn file_from_bytes(data: &Value, name: &str) -> Result<Value, ApiError> {
    let bytes: Vec<u8> = match data {
        Value::String(s) => s.as_bytes().to_vec(),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_u64().filter(|b| *b <= 255).map(|b| b as u8))
            .collect::<Option<_>>()
            .ok_or_else(|| bad("fileFromBytes: the data must be a string or an array of bytes."))?,
        _ => {
            return Err(bad(
                "fileFromBytes: the data must be a string or an array of bytes.",
            ));
        }
    };
    keep_file("fileFromBytes", bytes, name)
}

/// `$filesystem.fileFromPath(path)`: a file on the server's disk. With `hooks.files_dir` set it
/// stays inside that directory (or the hooks directory), like the other file functions; without
/// it any path can be read, as in PocketBase.
fn file_from_path(shared: &Shared, path: &str) -> Result<Value, ApiError> {
    let confined;
    let path = if let Some(root) = &shared.files_dir {
        let given = Path::new(path);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            root.join(given)
        };
        // (one answer for a path that can't be resolved and one that leads out: neither the
        // server's directories nor which paths exist are told to the handler)
        let refused = || {
            bad(format!(
                "fileFromPath: {path} can't be read: it is missing or outside the hooks directory and hooks.files_dir."
            ))
        };
        let real = crate::fsutil::canonicalize(&joined).map_err(|_| refused())?;
        if !inside(&shared.dir, &real) && !crate::fsutil::is_within(&real, root) {
            return Err(refused());
        }
        confined = real;
        confined.as_path()
    } else {
        Path::new(path)
    };
    // (opened once: the checks and the read are of the same file, whatever happens to the path
    // meanwhile, and a file that grows or has no size is read only up to the limit)
    let read_failed = |e: std::io::Error| bad(format!("fileFromPath: can't read {path:?}: {e}"));
    let file = std::fs::File::open(path).map_err(read_failed)?;
    let meta = file.metadata().map_err(read_failed)?;
    if !meta.is_file() {
        return Err(bad(format!("fileFromPath: {path:?} isn't a file.")));
    }
    if meta.len() > MAX_FILE_BYTES as u64 {
        return Err(bad("fileFromPath: the file is too large."));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_FILE_BYTES as u64 + 1),
        &mut bytes,
    )
    .map_err(read_failed)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(bad("fileFromPath: the file is too large."));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    keep_file("fileFromPath", bytes, &name)
}

/// The most bytes of a response `$http.send` reads.
const MAX_HTTP_RESPONSE: usize = 64 << 20;

/// Longest download of `$filesystem.fileFromURL` (seconds).
const FILE_URL_TIMEOUT: u64 = 60;

/// Runs a call that reads from the database to its end, or, with `hooks.db_wait_seconds`, for at
/// most that long: past it the call fails in the hook (a handler that waits for a row lock would
/// hold its runtime until the lock is released). Only reads are bounded this way: a write that
/// is dropped may still commit, and must not be reported as having timed out (a write is bounded
/// by `database.statement_timeout`, which the database itself enforces).
fn block<T>(
    shared: &Shared,
    handle: &tokio::runtime::Handle,
    call: impl std::future::Future<Output = Result<T, ApiError>>,
) -> Result<T, ApiError> {
    match shared.db_wait {
        Some(limit) => handle.block_on(async {
            tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
                Err(bad(format!(
                    "The database didn't answer within hooks.db_wait_seconds ({} s).",
                    limit.as_secs()
                )))
            })
        }),
        None => handle.block_on(call),
    }
}

/// What hooks may reach over the network (`hooks.guard_http`, `hooks.allow_hosts`).
pub(super) struct HttpGuard {
    pub(super) enabled: bool,
    /// Lowercase hosts that may be reached although they are private.
    pub(super) allow_hosts: Vec<String>,
}

/// `$filesystem.fileFromURL(url)`: downloads a file (http or https, up to the size limit).
async fn file_from_url(url: &str, guard: &HttpGuard) -> Result<Value, ApiError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| bad("fileFromURL: invalid URL."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(bad("fileFromURL: only http and https URLs are supported."));
    }
    let mut response = if guard.enabled {
        crate::http::send_for_hook(
            reqwest::Method::GET,
            parsed.as_str(),
            &[],
            None,
            Duration::from_secs(FILE_URL_TIMEOUT),
            &guard.allow_hosts,
        )
        .await
        .map_err(|e| bad(format!("fileFromURL: the request failed: {e}")))?
    } else {
        crate::http::client()
            .get(parsed.clone())
            .timeout(Duration::from_secs(FILE_URL_TIMEOUT))
            .send()
            .await
            .map_err(|e| bad(format!("fileFromURL: the request failed: {e}")))?
    };
    if !response.status().is_success() {
        return Err(bad(format!(
            "fileFromURL: the server answered {}.",
            response.status().as_u16()
        )));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_FILE_BYTES as u64)
    {
        return Err(bad("fileFromURL: the file is too large."));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| bad(format!("fileFromURL: failed to read the response: {e}")))?
    {
        if bytes.len() + chunk.len() > MAX_FILE_BYTES {
            return Err(bad("fileFromURL: the file is too large."));
        }
        bytes.extend_from_slice(&chunk);
    }
    let name = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back().map(str::to_string))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "file".into());
    keep_file("fileFromURL", bytes, &name)
}

/// Keeps a file for the running job and returns its JavaScript value.
fn keep_file(function: &str, bytes: Vec<u8>, name: &str) -> Result<Value, ApiError> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(bad(format!("{function}: the file is too large.")));
    }
    if name.trim().is_empty() {
        return Err(bad(format!("{function}: the file needs a name.")));
    }
    let token = crate::ids::random_id(24);
    let size = bytes.len();
    UPLOADS.with(|u| {
        u.borrow_mut().insert(
            token.clone(),
            Upload {
                key: String::new(),
                original_name: name.to_string(),
                data: bytes.into(),
                staged: None,
            },
        )
    });
    Ok(json!({ "_upload": token, "name": name, "originalName": name, "size": size }))
}

/// The upload behind a file value of a record (`{"_upload": token, ...}`).
fn upload_of(value: &Value) -> Option<Result<Upload, ApiError>> {
    let token = value.get("_upload")?.as_str()?;
    Some(
        UPLOADS
            .with(|u| u.borrow().get(token).cloned())
            .ok_or_else(|| {
                bad("The file is no longer available (files live for one handler run).")
            }),
    )
}

/// Moves the files in record data to uploads: a field set to files (or to a list mixing
/// kept file names and files) keeps those names and appends the files.
pub(super) fn take_files(data: &mut Map<String, Value>) -> Result<Vec<Upload>, ApiError> {
    let mut uploads = Vec::new();
    for (key, value) in data.iter_mut() {
        let items: Vec<Value> = match value {
            Value::Array(items) => items.clone(),
            Value::Object(_) => vec![value.clone()],
            _ => continue,
        };
        if !items.iter().any(|v| v.get("_upload").is_some()) {
            continue;
        }
        let mut kept = Vec::new();
        for item in items {
            match upload_of(&item) {
                Some(upload) => {
                    let mut upload = upload?;
                    upload.key = format!("{key}+");
                    uploads.push(upload);
                }
                None => kept.push(item),
            }
        }
        *value = Value::Array(kept);
    }
    Ok(uploads)
}

/// Longest `sleep()`.
const MAX_SLEEP_MS: u64 = 60_000;
/// Longest `$http.send` timeout (seconds).
const MAX_HTTP_TIMEOUT: u64 = 300;

pub(super) fn bad(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

pub(super) fn internal(err: impl Into<anyhow::Error>) -> ApiError {
    ApiError::internal(err.into())
}

pub(super) fn call(shared: &Arc<Shared>, name: &str, args: &str) -> String {
    let args: Vec<Value> = serde_json::from_str(args).unwrap_or_default();
    // a panic in a native function fails the call, not the runtime
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(shared, name, &args)))
            .unwrap_or_else(|_| {
                Err(internal(anyhow::anyhow!(
                    "the native function {name:?} panicked"
                )))
            });
    envelope(result)
}

pub(super) struct Args<'a>(pub(super) &'a [Value]);

impl Args<'_> {
    pub(super) fn value(&self, i: usize) -> Value {
        self.0.get(i).cloned().unwrap_or(Value::Null)
    }
    pub(super) fn str(&self, i: usize) -> String {
        match self.0.get(i) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    }
    pub(super) fn int(&self, i: usize) -> i64 {
        self.0.get(i).and_then(Value::as_f64).unwrap_or(0.0) as i64
    }
    pub(super) fn object(&self, i: usize) -> Map<String, Value> {
        match self.0.get(i) {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        }
    }
}

/// An operation on `$app.store()`: the operation, the key and the value.
fn store(shared: &Shared, a: &Args<'_>) -> Value {
    let mut store = shared.store.lock().unwrap_or_else(|e| e.into_inner());
    let key = a.str(1);
    match a.str(0).as_str() {
        "get" => store.get(&key).cloned().unwrap_or(Value::Null),
        "set" => {
            store.insert(key, a.value(2));
            Value::Null
        }
        "has" => Value::Bool(store.contains_key(&key)),
        "remove" => {
            store.remove(&key);
            Value::Null
        }
        "removeAll" => {
            store.clear();
            Value::Null
        }
        _ => Value::Object(store.clone()),
    }
}

fn run(shared: &Arc<Shared>, name: &str, args: &[Value]) -> Result<Value, ApiError> {
    let a = Args(args);
    let handle = &shared.handle;
    // calls that don't need the app
    match name {
        "isReady" => return Ok(Value::Bool(shared.core().is_ok())),
        "randomString" => return Ok(Value::String(random_string(a.int(0), &a.str(1))?)),
        "randomStringByRegex" => {
            return crate::ids::generate(&a.str(0))
                .map(Value::String)
                .map_err(ApiError::bad_request);
        }
        "uuidV7" => return Ok(Value::String(crate::ids::uuid_v7())),
        "hash" => return Ok(Value::String(hash(&a.str(0), &a.str(1))?)),
        "hmac" => {
            use hmac::{KeyInit, Mac};
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(a.str(1).as_bytes())
                .expect("HMAC accepts any key length");
            mac.update(a.str(0).as_bytes());
            return Ok(Value::String(hex::encode(mac.finalize().into_bytes())));
        }
        "equal" => {
            return Ok(Value::Bool(crate::ids::constant_time_eq(
                &a.str(0),
                &a.str(1),
            )));
        }
        "env" => return Ok(Value::String(std::env::var(a.str(0)).unwrap_or_default())),
        "sleep" => {
            std::thread::sleep(Duration::from_millis(
                (a.int(0).max(0) as u64).min(MAX_SLEEP_MS),
            ));
            return Ok(Value::Null);
        }
        "resolveModule" => return resolve_module(shared, &a.str(0)),
        "keepModule" => {
            keep_module(shared, a.str(0).into(), a.str(1));
            return Ok(Value::Null);
        }
        "requestSet" => {
            crate::records::marks::set_value_on_thread(a.str(0), a.value(1));
            return Ok(Value::Null);
        }
        // (a list of the value, or nothing where none was kept)
        "requestGet" => {
            let value = crate::records::marks::value_on_thread(&a.str(0));
            return Ok(Value::Array(value.into_iter().collect()));
        }
        "store" => return Ok(store(shared, &a)),
        "fsRead" => return fs_read(shared, &a.str(0), &a.str(1)),
        "fsList" => return fs_list(shared, &a.str(0)),
        "fsStat" => return fs_stat(shared, &a.str(0), &a.str(1)),
        "fsResolve" => return fs_path(shared, &a.str(0)).map(|p| json!(p.to_string_lossy())),
        "readTextFile" => return read_text_file(shared, &a.str(0)),
        "fileFromBytes" => return file_from_bytes(&a.value(0), &a.str(1)),
        "fileFromPath" => return file_from_path(shared, &a.str(0)),
        "fileFromURL" => {
            return handle.block_on(file_from_url(&a.str(0), &shared.http_guard));
        }
        "http" => return handle.block_on(http(&a, &shared.http_guard)),
        _ => {}
    }

    let core = shared.core()?;
    // `$app.runInTransaction` outside a migration
    match name {
        "txBegin" => return super::migrate::begin_hook_tx(shared, &core).map(Value::Bool),
        "txCommit" | "txRollback" => {
            super::migrate::end_hook_tx(&core, handle, name == "txCommit")?;
            return Ok(Value::Null);
        }
        _ => {}
    }
    // in a migration (or `runInTransaction`), the database calls run in its transaction
    if let Some(tx) = super::migrate::current() {
        if let Some(result) = super::migrate::call_in_tx(&tx, handle, name, &a) {
            return result;
        }
    }
    match name {
        "saveCollection" => {
            let saved =
                handle.block_on(crate::collections::api::save_definition(&core, a.value(0)))?;
            Ok(collection_json(&saved))
        }
        "deleteCollection" => {
            handle.block_on(crate::collections::api::delete_collection(&core, &a.str(0)))?;
            Ok(Value::Null)
        }
        "importCollections" => {
            let items = match a.value(0) {
                Value::Array(items) => items,
                _ => return Err(bad("importCollections expects a list of collections.")),
            };
            let delete_missing = a.value(1).as_bool().unwrap_or(false);
            handle.block_on(crate::collections::api::import_definitions(
                &core,
                items,
                delete_missing,
            ))?;
            Ok(Value::Null)
        }
        // PocketBase's $app.createBackup(ctx, name) and $app.restoreBackup(ctx, name)
        "createBackup" => {
            let name = match a.str(0) {
                name if name.is_empty() => format!(
                    "slonbase_backup_{}.zip",
                    chrono::Utc::now().format("%Y%m%d%H%M%S")
                ),
                name => name,
            };
            handle.block_on(crate::backups::create(&core, &name))?;
            Ok(Value::Null)
        }
        "restoreBackup" => {
            handle.block_on(crate::backups::restore(&core, &a.str(0)))?;
            Ok(Value::Null)
        }
        "saveSettings" => {
            let settings = handle.block_on(crate::settings::apply_patch(&core, a.object(0)))?;
            serde_json::to_value(&settings).map_err(internal)
        }
        "collection" => Ok(collection_json(core.collection(&a.str(0))?.as_ref())),
        "collections" => Ok(Value::Array(
            core.registry()
                .all()
                .iter()
                .map(|c| collection_json(c))
                .collect(),
        )),
        "knownRecord" => Ok(
            crate::records::marks::stored_on_thread(&a.str(0), &a.str(1))
                .map(Value::Object)
                .unwrap_or(Value::Null),
        ),
        "findRecordById" => {
            Ok(
                block(shared, handle, core.find_record_by_id(&a.str(0), &a.str(1)))?
                    .map(Value::Object)
                    .unwrap_or(Value::Null),
            )
        }
        "findRecordsByFilter" => {
            let records = block(
                shared,
                handle,
                core.find_records_by_filter(
                    &a.str(0),
                    &a.str(1),
                    &a.str(2),
                    a.int(3),
                    a.int(4),
                    &a.object(5),
                ),
            )?;
            Ok(Value::Array(
                records.into_iter().map(Value::Object).collect(),
            ))
        }
        "countRecords" => Ok(json!(block(
            shared,
            handle,
            core.count_records(&a.str(0), &a.str(1), &a.object(2))
        )?)),
        "save" => {
            let mut data = a.object(1);
            let uploads = take_files(&mut data)?;
            Ok(Value::Object(handle.block_on(
                core.save_record_with_files(&a.str(0), data, uploads),
            )?))
        }
        "delete" => {
            handle.block_on(core.delete_record(&a.str(0), &a.str(1)))?;
            Ok(Value::Null)
        }
        "validatePassword" => {
            let values = stored_values_any(shared, handle, &core, &a.str(0), &a.str(1))?;
            let hash = values
                .get(FIELD_PASSWORD)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if hash.is_empty() {
                return Ok(Value::Bool(false));
            }
            Ok(Value::Bool(handle.block_on(
                crate::records::values::verify_password(a.str(2), hash),
            )?))
        }
        "authToken" => {
            let record = auth_record(shared, handle, &core, &a.str(0), &a.str(1))?;
            Ok(Value::String(record.issue_auth_token(&core, None, true)))
        }
        // record.newVerificationToken(), newPasswordResetToken(), newEmailChangeToken(email),
        // newFileToken(), newStaticAuthToken(seconds)
        "recordToken" => {
            use crate::auth::TokenType;
            let record = auth_record(shared, handle, &core, &a.str(0), &a.str(1))?;
            let kind = match a.str(2).as_str() {
                "verification" => TokenType::Verification,
                "passwordReset" => TokenType::PasswordReset,
                "emailChange" => TokenType::EmailChange,
                "file" => TokenType::File,
                "staticAuth" => {
                    let duration = Some(a.int(3)).filter(|d| *d > 0);
                    return Ok(Value::String(
                        record.issue_auth_token(&core, duration, false),
                    ));
                }
                other => return Err(bad(format!("Unknown token type {other:?}."))),
            };
            let new_email = a.str(3);
            Ok(Value::String(crate::records::auth_api::record_token(
                &core,
                &record,
                kind,
                Some(new_email.as_str()).filter(|e| !e.is_empty()),
            )))
        }
        // $mails.sendRecordVerification(app, record), ...
        "sendRecordMail" => {
            use crate::records::{auth_api, otp};
            // the emails are sent in the background, on the async runtime
            let _runtime = handle.enter();
            let record = auth_record(shared, handle, &core, &a.str(1), &a.str(2))?;
            if record.email().is_empty() {
                return Err(bad("The record has no email."));
            }
            match a.str(0).as_str() {
                "verification" => auth_api::send_verification(&core, &record),
                "passwordReset" => auth_api::send_password_reset(&core, &record),
                "emailChange" => auth_api::send_email_change(&core, &record, &a.str(3)),
                "otp" => otp::send_otp(&core, &record, &a.str(3), &a.str(4)),
                "authAlert" => auth_api::send_auth_alert(&core, &record, &a.str(3)),
                other => return Err(bad(format!("Unknown email {other:?}."))),
            }
            Ok(Value::Null)
        }
        "dbQuery" => {
            // the collection of $app.recordQuery()
            let records = match a.str(3) {
                name if name.is_empty() => None,
                name => Some(core.collection(&name)?),
            };
            handle.block_on(db_query(
                &core,
                &a.str(0),
                &a.object(1),
                &a.str(2),
                records.as_deref(),
            ))
        }
        "settings" => serde_json::to_value(&*core.settings()).map_err(internal),
        "sendMail" => {
            let to: Vec<String> = match a.value(0) {
                Value::Array(items) => items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            if to.is_empty() {
                return Err(bad("The message has no recipients."));
            }
            for address in to {
                handle
                    .block_on(core.send_mail_now(crate::mail::Message {
                        to: address,
                        subject: a.str(1),
                        html: a.str(2),
                    }))
                    .map_err(internal)?;
            }
            Ok(Value::Null)
        }
        "extSettings" => {
            let name = a.str(0);
            let Some(form) = core.hooks.settings_forms().iter().find(|f| f.name == name) else {
                return Err(bad(format!(
                    "No settings page {name:?} is declared (settingsAdd)."
                )));
            };
            Ok(Value::Object(
                form.values(core.settings().extensions.get(&name)),
            ))
        }
        "templateSend" => {
            let to: Vec<String> = match a.value(1) {
                Value::Array(items) => items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            if to.is_empty() {
                return Err(bad("The message has no recipients."));
            }
            let data = match a.value(2) {
                data @ Value::Object(_) => data,
                _ => json!({}),
            };
            let sent = handle
                .block_on(crate::templates::send(&core, &a.str(0), &to, &data))
                .map_err(|f| match f.retry {
                    true => internal(anyhow::anyhow!(f.message)),
                    false => bad(f.message),
                })?;
            Ok(json!(sent))
        }
        other => Err(bad(format!("Unknown native function {other:?}."))),
    }
}

/// Largest template file `$template.loadFiles()` reads.
const MAX_TEMPLATE_BYTES: u64 = 8 << 20;

/// A text file for `$template.loadFiles()` (relative paths are relative to the hooks
/// directory).
fn read_text_file(shared: &Shared, path: &str) -> Result<Value, ApiError> {
    let given = Path::new(path);
    let joined = if given.is_absolute() {
        given.to_path_buf()
    } else {
        shared.dir.join(given)
    };
    // as modules are: the real path (links followed) must be inside the hooks directory, or the
    // one `hooks.files_dir` names, so a path a hook builds from what a client sent (`..`, an
    // absolute path) can't read other files
    // a missing file and one outside get the same answer, so a hook can't use the error to
    // find out which files exist elsewhere
    let refused = || {
        bad(format!(
            "{} can't be read: it is missing or outside the hooks directory (and \
             hooks.files_dir).",
            joined.display()
        ))
    };
    let path = crate::fsutil::canonicalize(&joined).map_err(|_| refused())?;
    let allowed = inside(&shared.dir, &path)
        || shared
            .files_dir
            .as_ref()
            .is_some_and(|root| crate::fsutil::is_within(&path, root));
    if !allowed {
        return Err(refused());
    }
    // (opened once, and read up to the limit: the checks and the read are of the same file)
    let failed = |e: std::io::Error| bad(format!("Failed to read {}: {e}.", path.display()));
    let file = std::fs::File::open(&path).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(bad(format!("{} isn't a file.", path.display())));
    }
    if meta.len() > MAX_TEMPLATE_BYTES {
        return Err(bad(format!("{} is too large.", path.display())));
    }
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, MAX_TEMPLATE_BYTES + 1),
        &mut text,
    )
    .map_err(failed)?;
    if text.len() as u64 > MAX_TEMPLATE_BYTES {
        return Err(bad(format!("{} is too large.", path.display())));
    }
    Ok(Value::String(text))
}

/// The most a hook may read from a file at once.
const MAX_FILE_READ: u64 = 32 * 1024 * 1024;
/// The most entries of one directory a hook is given.
const MAX_DIR_ENTRIES: usize = 10_000;

/// A path a hook gave, as a real path inside `hooks.files_dir` (relative paths are read from
/// it); a path that leads out of it, by `..` or a link, is refused.
fn fs_path(shared: &Shared, path: &str) -> Result<PathBuf, ApiError> {
    fs_path_within(shared, path, "")
}

/// [`fs_path`], and, when `within` is a directory (a `dirFS`), the real path must be inside it
/// too, so a link in it can't lead to a sibling that is only inside `hooks.files_dir`.
fn fs_path_within(shared: &Shared, path: &str, within: &str) -> Result<PathBuf, ApiError> {
    let root = shared.files_dir.as_ref().ok_or_else(|| {
        bad("File access is off: set hooks.files_dir to the directory hooks may read.")
    })?;
    let given = Path::new(path);
    let joined = if given.is_absolute() {
        given.to_path_buf()
    } else {
        root.join(given)
    };
    // a missing path and one outside get the same answer, so a hook can't use the error to
    // find out which files exist elsewhere
    let refused = || bad(format!("{path} is missing or outside hooks.files_dir."));
    let real = crate::fsutil::canonicalize(&joined).map_err(|_| refused())?;
    if !crate::fsutil::is_within(&real, root) {
        return Err(refused());
    }
    if !within.is_empty() {
        let narrow = fs_path(shared, within)?;
        if !crate::fsutil::is_within(&real, &narrow) {
            return Err(bad(format!(
                "{path} is outside the directory it is served from."
            )));
        }
    }
    Ok(real)
}

/// `$os.readFile(path)`: a file's bytes, as base64.
fn fs_read(shared: &Shared, path: &str, within: &str) -> Result<Value, ApiError> {
    use base64::Engine;
    let real = fs_path_within(shared, path, within)?;
    // (opened once, and read up to the limit: the checks and the read are of the same file)
    let failed = |e: std::io::Error| bad(format!("{path}: {e}."));
    // (not blocking: opening a FIFO would otherwise wait for a writer before the check below)
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(&real).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(bad(format!("{path} isn't a file.")));
    }
    if meta.len() > MAX_FILE_READ {
        return Err(bad(format!("{path} is too large to read.")));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_FILE_READ + 1),
        &mut bytes,
    )
    .map_err(failed)?;
    if bytes.len() as u64 > MAX_FILE_READ {
        return Err(bad(format!("{path} is too large to read.")));
    }
    Ok(Value::String(
        base64::engine::general_purpose::STANDARD.encode(bytes),
    ))
}

/// The entries of a directory, by name: `[{name, isDir}]`.
fn fs_list(shared: &Shared, path: &str) -> Result<Value, ApiError> {
    let real = fs_path(shared, path)?;
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(&real)
        .map_err(|e| bad(format!("{path}: {e}.")))?
        .flatten()
        .take(MAX_DIR_ENTRIES)
        .map(|e| {
            let is_dir = e.path().is_dir();
            (e.file_name().to_string_lossy().to_string(), is_dir)
        })
        .collect();
    entries.sort();
    Ok(Value::Array(
        entries
            .into_iter()
            .map(|(name, is_dir)| json!({ "name": name, "isDir": is_dir }))
            .collect(),
    ))
}

/// A file's or directory's kind and size.
fn fs_stat(shared: &Shared, path: &str, within: &str) -> Result<Value, ApiError> {
    let real = fs_path_within(shared, path, within)?;
    let meta = std::fs::metadata(&real).map_err(|e| bad(format!("{path}: {e}.")))?;
    Ok(json!({ "isDir": meta.is_dir(), "size": meta.len() }))
}

/// A record of an auth collection, with its secrets.
/// [`stored_values`], read in the transaction the calls of this thread run in, if there is one
/// (so that a record saved there is seen as saved).
fn stored_values_any(
    shared: &Shared,
    handle: &tokio::runtime::Handle,
    core: &Core,
    collection: &str,
    id: &str,
) -> Result<Map<String, Value>, ApiError> {
    match super::migrate::current() {
        Some(ctx) => ctx.stored_values(handle, collection, id),
        None => block(shared, handle, stored_values(core, collection, id)),
    }
}

fn auth_record(
    shared: &Shared,
    handle: &tokio::runtime::Handle,
    core: &Core,
    collection: &str,
    id: &str,
) -> Result<AuthRecord, ApiError> {
    // (the collection as the transaction has it, with what it changed)
    let c = match super::migrate::current() {
        Some(ctx) => ctx.collection(collection)?,
        None => core.collection(collection)?,
    };
    if !c.is_auth() {
        return Err(bad("The record isn't from an auth collection."));
    }
    let values = stored_values_any(shared, handle, core, collection, id)?;
    Ok(AuthRecord {
        collection: c,
        values,
        refreshable: true,
    })
}

/// All values of a record, secrets included.
async fn stored_values(
    core: &Core,
    collection: &str,
    id: &str,
) -> Result<Map<String, Value>, ApiError> {
    let c = core.collection(collection)?;
    let client = core.db().get().await?;
    crate::records::store::find_by_id(&client, &c, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)
}

fn random_string(len: i64, alphabet: &str) -> Result<String, ApiError> {
    if !(0..=10_000).contains(&len) {
        return Err(bad("Invalid random string length."));
    }
    if alphabet.is_empty() {
        let chars: Vec<char> = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
            .chars()
            .collect();
        return Ok(pick(&chars, len as usize));
    }
    let chars: Vec<char> = alphabet.chars().collect();
    Ok(pick(&chars, len as usize))
}

/// Uniformly random characters (rejection sampling over 32-bit values).
fn pick(chars: &[char], len: usize) -> String {
    let n = chars.len() as u64;
    let limit = (u32::MAX as u64 + 1) / n * n;
    let mut out = String::with_capacity(len);
    while out.chars().count() < len {
        let mut buf = [0u8; 4];
        rand::fill(&mut buf);
        let v = u32::from_le_bytes(buf) as u64;
        if v < limit {
            out.push(chars[(v % n) as usize]);
        }
    }
    out
}

fn hash(algorithm: &str, text: &str) -> Result<String, ApiError> {
    use sha2::Digest;
    Ok(match algorithm {
        "sha256" => hex::encode(sha2::Sha256::digest(text.as_bytes())),
        "sha512" => hex::encode(sha2::Sha512::digest(text.as_bytes())),
        "md5" => hex::encode(md5::Md5::digest(text.as_bytes())),
        other => return Err(bad(format!("Unknown hash {other:?}."))),
    })
}

/// Keeps the source of a module that loaded, so that a changed file doesn't reach the running
/// hooks. One that failed is read from disk again.
fn keep_module(shared: &Shared, path: std::path::PathBuf, source: String) {
    if let Some(modules) = &shared.modules {
        let mut modules = modules.lock().unwrap_or_else(|e| e.into_inner());
        modules.entry(path).or_insert(source);
    }
}

fn resolve_module(shared: &Shared, path: &str) -> Result<Value, ApiError> {
    let candidate = std::path::Path::new(path);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        shared.dir.join(candidate)
    };
    let resolved = crate::fsutil::canonicalize(&candidate)
        .map_err(|_| bad(format!("Cannot find module {path:?}.")))?;
    if !inside(&shared.dir, &resolved) {
        return Err(bad("Modules must be inside the hooks directory."));
    }
    let read = || {
        std::fs::read_to_string(&resolved).map_err(|_| bad(format!("Cannot read module {path:?}.")))
    };
    let kept = shared.modules.as_ref().and_then(|modules| {
        let modules = modules.lock().unwrap_or_else(|e| e.into_inner());
        modules.get(&resolved).cloned()
    });
    let source = match kept {
        Some(source) => source,
        None => read()?,
    };
    Ok(json!({ "path": resolved.to_string_lossy(), "source": source }))
}

async fn http(a: &Args<'_>, guard: &HttpGuard) -> Result<Value, ApiError> {
    let url = a.str(0);
    let method = reqwest::Method::from_bytes(a.str(1).as_bytes())
        .map_err(|_| bad("Invalid HTTP method."))?;
    let timeout = (a.int(4).max(1) as u64).min(MAX_HTTP_TIMEOUT);
    let body = a.str(3);
    let mut response = if guard.enabled {
        let headers: Vec<(String, String)> = a
            .object(2)
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.as_str()?.to_string())))
            .collect();
        crate::http::send_for_hook(
            method,
            &url,
            &headers,
            Some(body).filter(|b| !b.is_empty()),
            Duration::from_secs(timeout),
            &guard.allow_hosts,
        )
        .await
        .map_err(|e| bad(format!("The HTTP request failed: {e}")))?
    } else {
        let mut request = crate::http::client()
            .request(method, &url)
            .timeout(Duration::from_secs(timeout));
        for (name, value) in a.object(2) {
            if let Some(value) = value.as_str() {
                request = request.header(name, value);
            }
        }
        if !body.is_empty() {
            request = request.body(body);
        }
        request
            .send()
            .await
            .map_err(|e| bad(format!("The HTTP request failed: {e}")))?
    };
    let status = response.status().as_u16();
    let mut headers = Map::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers.insert(name.to_string(), Value::String(value.to_string()));
        }
    }
    // read as it comes, up to a limit: the response is a text in the hook's memory (which
    // `hooks.memory_limit_mb` bounds), but it is read here, outside of that, and a server that
    // sends without end would fill the process's
    let too_large = || {
        bad(format!(
            "The HTTP response is larger than {} MB.",
            MAX_HTTP_RESPONSE >> 20
        ))
    };
    if response
        .content_length()
        .is_some_and(|len| len > MAX_HTTP_RESPONSE as u64)
    {
        return Err(too_large());
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| bad(format!("Failed to read the HTTP response: {e}")))?
    {
        if body.len() + chunk.len() > MAX_HTTP_RESPONSE {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    let raw = String::from_utf8_lossy(&body).into_owned();
    Ok(json!({ "statusCode": status, "headers": headers, "raw": raw }))
}

/// A SQL literal for a `{:name}` placeholder. Text is dollar-quoted with a tag it doesn't
/// contain, so no escaping mode of the server can end it early.
fn literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        // (a negative number in parentheses: after a minus, `x-{:n}` would otherwise start a
        // `--` comment that hides the rest of the line)
        Value::Number(n) => match n.to_string() {
            text if text.starts_with('-') => format!("({text})"),
            text => text,
        },
        Value::String(s) => dollar_quote(s),
        other => dollar_quote(&other.to_string()),
    }
}

fn dollar_quote(text: &str) -> String {
    let mut tag = String::from("$sb$");
    while closes_early(text, &tag) {
        tag = format!("$sb{}$", crate::ids::random_id(8));
    }
    format!("{tag}{text}{tag}")
}

/// Whether `tag` would close a dollar quote of `text` before its end: the tag is in the text, or
/// it is made of the end of the text and the start of the closing tag (`$sb` then `$sb$` makes
/// `$sb$` at the end of the text).
fn closes_early(text: &str, tag: &str) -> bool {
    text.contains(tag)
        || (1..tag.len()).any(|k| text.ends_with(&tag[..k]) && tag[k..] == tag[..tag.len() - k])
}

/// Quotes `{{table}}` and `[[column]]` names, as PocketBase's dbx does (`a.b` becomes
/// `"a"."b"`).
fn quote_names(sql: &str) -> String {
    static NAMES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\{\{([\w\-. ]+)\}\}|\[\[([\w\-. ]+)\]\]").expect("valid regex")
    });
    NAMES
        .replace_all(sql, |caps: &regex::Captures| {
            let name = caps
                .get(1)
                .or_else(|| caps.get(2))
                .expect("a group")
                .as_str();
            name.split('.')
                .map(|part| format!("\"{part}\""))
                .collect::<Vec<_>>()
                .join(".")
        })
        .into_owned()
}

/// Binds `{:name}` parameters as literals, after quoting names (so values aren't quoted).
fn bind(sql: &str, params: &Map<String, Value>) -> Result<String, ApiError> {
    let sql = &quote_names(sql);
    static PARAMS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\{:(\w+)\}").expect("valid regex"));
    let mut missing = None;
    let bound = PARAMS.replace_all(sql, |caps: &regex::Captures| match params.get(&caps[1]) {
        Some(value) => literal(value),
        None => {
            missing = Some(caps[1].to_string());
            String::new()
        }
    });
    if let Some(name) = missing {
        return Err(bad(format!("Missing query parameter {name:?}.")));
    }
    Ok(bound.into_owned())
}

async fn db_query(
    core: &Arc<Core>,
    sql: &str,
    params: &Map<String, Value>,
    mode: &str,
    records: Option<&Collection>,
) -> Result<Value, ApiError> {
    let mut client = core.db().get().await?;
    let lower = sql.to_ascii_lowercase();
    // statements that can't run in a transaction block keep a session search path, reset
    // before the connection goes back
    // (told by the command the statement is, not by a word anywhere in it: an UPDATE that
    // mentions "concurrently" is an ordinary write, and runs in a transaction like the rest)
    let head = lower
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ");
    let outside_transaction = [
        "create index concurrently",
        "create unique index concurrently",
        "drop index concurrently",
        "vacuum",
        "create database",
        "drop database",
        "alter system",
    ]
    .iter()
    .any(|k| head.starts_with(k))
        || (head.starts_with("reindex") && lower.contains("concurrently"));
    let result = if outside_transaction {
        client
            .batch_execute("SET search_path = slonbase, public")
            .await
            .map_err(internal)?;
        let result = run_query(&client, sql, params, mode, records).await;
        if client.batch_execute("RESET search_path").await.is_err() {
            // not back to the pool with this search path
            let _ = deadpool_postgres::Object::take(client);
            return finish_query(core, sql, result).await;
        }
        result
    } else {
        // the search path for this query only, in its own transaction (so it stays correct
        // behind a pooler in transaction mode, which may change connections between statements)
        let tx = client.transaction().await.map_err(internal)?;
        crate::origin::mark(&tx).await.map_err(internal)?;
        tx.batch_execute(crate::collections::view::SEARCH_PATH)
            .await
            .map_err(internal)?;
        let result = run_query(&tx, sql, params, mode, records).await;
        if result.is_ok() {
            tx.commit().await.map_err(internal)?;
        } else {
            let _ = tx.rollback().await;
        }
        result
    };
    finish_query(core, sql, result).await
}

/// After a hook's query: tell the other instances about what it changed.
async fn finish_query(
    core: &Arc<Core>,
    sql: &str,
    result: Result<Value, ApiError>,
) -> Result<Value, ApiError> {
    let mut ledger = crate::ledger::Ledger::default();
    // row changes reach the realtime triggers (the poller picks up what they recorded), a
    // TRUNCATE doesn't
    if sql.to_ascii_lowercase().contains("truncate") {
        ledger.changed_unreported();
    } else {
        ledger.wrote_unattributed();
    }
    ledger.apply(core, result).await
}

/// `$app.db().newQuery(sql)` run in the transaction `client`, with collections found by their
/// unqualified names (the transaction's search path comes back after).
pub(super) async fn db_query_in(
    client: &impl deadpool_postgres::GenericClient,
    sql: &str,
    params: &Map<String, Value>,
    mode: &str,
    records: Option<&Collection>,
) -> Result<Value, ApiError> {
    let previous: String = client
        .query_one("SELECT current_setting('search_path')", &[])
        .await
        .map_err(internal)?
        .get(0);
    client
        .batch_execute(crate::collections::view::SEARCH_PATH)
        .await
        .map_err(internal)?;
    let result = run_query(client, sql, params, mode, records).await?;
    client
        .execute("SELECT set_config('search_path', $1, true)", &[&previous])
        .await
        .map_err(internal)?;
    Ok(result)
}

/// Whether the stored collection is no longer the one `c` describes.
async fn changed_since(
    client: &impl deadpool_postgres::GenericClient,
    c: &Collection,
) -> Result<bool, ApiError> {
    let stored = client
        .query_opt(
            &format!(
                "SELECT {} FROM _slonbase.collections WHERE id = $1::text",
                crate::datetime::sql_format("updated")
            ),
            &[&c.id],
        )
        .await
        .map_err(internal)?;
    Ok(stored.map(|row| row.get::<_, String>(0)).as_ref() != Some(&c.updated))
}

/// Runs a query: `execute` returns the affected rows, `all` the rows as JSON objects, and with
/// `records` (`$app.recordQuery()`, whose query reads the collection's rows) the rows as
/// records of it. Unqualified names resolve with `client`'s search path.
async fn run_query(
    client: &impl deadpool_postgres::GenericClient,
    sql: &str,
    params: &Map<String, Value>,
    mode: &str,
    records: Option<&Collection>,
) -> Result<Value, ApiError> {
    let sql = bind(sql.trim().trim_end_matches(';'), params)?;
    let query_error = |e: tokio_postgres::Error| {
        let message = e
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_else(|| e.to_string());
        bad(format!("The query failed: {message}"))
    };
    let result = if let Some(c) = records {
        use crate::records::store::{ALIAS, record_json, row_values, select_list, visible_fields};
        let fields = visible_fields(c, true);
        let wrapped = format!("SELECT {} FROM ({sql}\n) {ALIAS}", select_list(&fields));
        let rows = client
            .query(wrapped.as_str(), &[])
            .await
            .map_err(query_error)?;
        let records = rows
            .iter()
            .map(|row| row_values(&fields, row).map(|values| record_json(c, values)))
            .collect::<Result<_, _>>();
        match records {
            Ok(records) => Value::Array(records),
            // a column of another type than its field: the query's doing, unless the
            // collection has changed since it was taken
            Err(err) => {
                return Err(if changed_since(client, c).await? {
                    ApiError::concurrent_change(err.to_string())
                } else {
                    query_error(err)
                });
            }
        }
    } else if mode == "execute" {
        let affected = client
            .execute(sql.as_str(), &[])
            .await
            .map_err(query_error)?;
        json!(affected)
    } else {
        // data-modifying statements work in WITH, so this also covers INSERT ... RETURNING
        let wrapped =
            format!("WITH _q AS ({sql}\n) SELECT coalesce(json_agg(_q), '[]'::json)::text FROM _q");
        let row = client
            .query_one(wrapped.as_str(), &[])
            .await
            .map_err(query_error)?;
        serde_json::from_str(&row.get::<_, String>(0)).map_err(internal)?
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_ending_in_the_tag_cannot_close_its_quote() {
        for text in ["foo$sb", "$sb", "x$", "$", "foo$sb$", "$s"] {
            let quoted = dollar_quote(text);
            let tag_end = quoted[1..].find('$').unwrap() + 2;
            let tag = &quoted[..tag_end];
            assert!(quoted.ends_with(tag));
            let inner = &quoted[tag.len()..quoted.len() - tag.len()];
            assert_eq!(inner, text);
            // the first closing tag PostgreSQL finds is the last thing in the quote
            assert_eq!(quoted[tag.len()..].find(tag), Some(inner.len()), "{text:?}");
        }
    }

    #[test]
    fn binds_literals() {
        let params = json!({ "s": "it's $sb$ done", "n": 2, "b": true, "z": null })
            .as_object()
            .cloned()
            .unwrap();
        let sql = bind("SELECT {:s}, {:n}, {:b}, {:z}", &params).unwrap();
        assert!(sql.starts_with("SELECT $sb"));
        assert!(
            !sql.starts_with("SELECT $sb$it"),
            "the tag changes when the text contains it"
        );
        assert!(sql.ends_with(", 2, TRUE, NULL"));
        assert!(bind("SELECT {:missing}", &params).is_err());
        // a negative number after a minus is a subtraction, not the start of a comment
        let negative = json!({ "n": -5, "f": -1.5 }).as_object().cloned().unwrap();
        assert_eq!(
            bind("SELECT 10-{:n}, 2-{:f} AND TRUE", &negative).unwrap(),
            "SELECT 10-(-5), 2-(-1.5) AND TRUE"
        );
        assert_eq!(
            bind(
                "SELECT [[t.title]] FROM {{posts}} WHERE [[n]] = {:n}",
                &params
            )
            .unwrap(),
            r#"SELECT "t"."title" FROM "posts" WHERE "n" = 2"#
        );
        let quoted = json!({ "v": "[[x]]" }).as_object().cloned().unwrap();
        assert_eq!(
            bind("SELECT {:v}", &quoted).unwrap(),
            "SELECT $sb$[[x]]$sb$",
            "values aren't quoted as names"
        );
    }

    #[test]
    fn random_strings() {
        assert_eq!(random_string(20, "").unwrap().len(), 20);
        assert!(
            random_string(50, "ab")
                .unwrap()
                .chars()
                .all(|c| c == 'a' || c == 'b')
        );
        assert!(random_string(-1, "").is_err());
    }
}
