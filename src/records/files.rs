//! File fields: uploads (multipart), storage, serving and thumbnails, compatible with
//! PocketBase.
//!
//! A file field stores file names (`photo_ab12cd34ef.jpg`); the files live at
//! `{collectionId}/{recordId}/{name}` in storage, thumbnails at
//! `{collectionId}/{recordId}/thumbs_{name}/{size}_{name}`.
//!
//! Request bodies (JSON or multipart) change file fields like PocketBase:
//! - `field` with uploads replaces the files; with names (or `""`/`[]`) keeps only those;
//! - `field+` appends uploads, `+field` prepends them;
//! - `field-` removes the named files.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::extract::Query;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::multipart::MultipartError;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use image::DynamicImage;
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::access::rule_sql;
use super::store::{self, ALIAS};
use super::values::{self, Values};
use crate::app::App;
use crate::auth::{RequestAuth, TokenType, try_authenticate_as};
use crate::collections::model::{Collection, Field, FieldKind, RuleAction};
use crate::collections::schema::table_ref;
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::filter::{Params, RequestContext};
use crate::hooks::DataEvent;
use crate::http_policy::WriteGate;
use crate::storage::Storage;
use crate::validation::Errors;

/// Default max size per file (same as PocketBase).
pub const DEFAULT_MAX_SIZE: i64 = 5 << 20;
/// Max size of a multipart request.
pub const MAX_MULTIPART_SIZE: usize = 128 << 20;
/// Max size of a JSON request body.
pub const MAX_JSON_SIZE: usize = 2 << 20;
/// Thumbnail size always allowed (used by admin dashboards).
const DEFAULT_THUMB: &str = "100x100";

const THUMBABLE: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
/// Types served inline; everything else is a download (same list as PocketBase).
const INLINE: &[&str] = &[
    "image/png",
    "image/jpg",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/x-icon",
    "image/bmp",
    "video/webm",
    "video/mp4",
    "video/3gpp",
    "video/quicktime",
    "video/x-ms-wmv",
    "audio/basic",
    "audio/aiff",
    "audio/mpeg",
    "audio/midi",
    "audio/mp3",
    "audio/wave",
    "audio/wav",
    "audio/x-wav",
    "audio/x-mpeg",
    "audio/x-m4a",
    "audio/aac",
    "application/pdf",
    "application/x-pdf",
];

pub fn record_prefix(collection_id: &str, record_id: &str) -> String {
    format!("{collection_id}/{record_id}")
}

fn file_key(collection_id: &str, record_id: &str, name: &str) -> String {
    format!("{collection_id}/{record_id}/{name}")
}

fn thumb_key(collection_id: &str, record_id: &str, name: &str, size: &str) -> String {
    format!("{collection_id}/{record_id}/thumbs_{name}/{size}_{name}")
}

fn thumbs_prefix(collection_id: &str, record_id: &str, name: &str) -> String {
    format!("{collection_id}/{record_id}/thumbs_{name}")
}

// ---------------------------------------------------------------------------
// names and types

/// A safe stored name: `{snake_case_name}_{random}{.ext}` (like PocketBase).
pub fn normalize_name(original: &str, data: &[u8]) -> String {
    let original = original.rsplit(['/', '\\']).next().unwrap_or_default();
    let (stem, ext) = match original.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext),
        _ => (original, ""),
    };
    let mut ext: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(20)
        .collect::<String>()
        .to_ascii_lowercase();
    if ext.is_empty() {
        ext = infer::get(data)
            .map(|t| t.extension().to_string())
            .unwrap_or_default();
    }

    let mut name = String::new();
    let mut last_underscore = true;
    let mut after_lower_or_digit = false;
    for c in stem.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase() && after_lower_or_digit {
                // camelCase -> snake_case (capitals in a row stay together, as in PocketBase)
                name.push('_');
            }
            name.push(c.to_ascii_lowercase());
            last_underscore = false;
        } else if !last_underscore {
            name.push('_');
            last_underscore = true;
        }
        after_lower_or_digit = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    let mut name = name.trim_matches('_').to_string();
    name.truncate(100);
    if name.len() < 3 {
        name.push_str(&crate::ids::random_id(10));
    }
    let random = crate::ids::random_id(10);
    if ext.is_empty() {
        format!("{name}_{random}")
    } else {
        format!("{name}_{random}.{ext}")
    }
}

/// The MIME type detected from the content. The file name is never trusted for binary
/// types: it only distinguishes between text formats (so a text file named `x.png` is
/// `text/plain`, not `image/png`).
pub fn detect_mime(data: &[u8], name: &str) -> String {
    if let Some(t) = infer::get(data) {
        return t.mime_type().to_string();
    }
    let sample = &data[..data.len().min(4096)];
    let text = match std::str::from_utf8(sample) {
        Ok(text) => Some(text),
        // a multi-byte character cut by the sample
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&sample[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    let Some(text) = text else {
        return "application/octet-stream".into();
    };
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg")) {
        return "image/svg+xml".into();
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "md" => "text/markdown",
        "xml" => "application/xml",
        _ => "text/plain",
    }
    .into()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

// ---------------------------------------------------------------------------
// request bodies

/// An uploaded file from a multipart request.
#[derive(Clone)]
pub struct Upload {
    /// The form key: `field`, `field+` or `+field`.
    pub key: String,
    pub original_name: String,
    pub data: Bytes,
    /// Where the file was stored before its write took a connection, if it was (see
    /// [`store_staged`]).
    pub staged: Option<Staged>,
}

/// The name a file sent with a write was stored under before the write took a connection, and
/// the record it was stored for: the write uses that name when it saves the file for the same
/// record.
#[derive(Clone, Debug)]
pub struct Staged {
    pub record_id: String,
    pub name: String,
    /// The record id was made for this write, and nothing knows it before the write commits: no
    /// removal of the record's files (see `remove_deleted`) can have taken the file meanwhile.
    pub fresh_id: bool,
    /// Why the file couldn't be stored then: the write fails with it rather than transfer the
    /// file again while it holds its connection.
    pub failed: Option<Box<ApiError>>,
}

/// A record request body: JSON, or multipart form data with uploads.
pub struct RecordBody {
    pub data: Map<String, Value>,
    pub uploads: Vec<Upload>,
    /// The keys of the form's file inputs that were left empty (their value is `""`).
    pub empty_files: Vec<String>,
    /// Form values are strings; JSON fields are parsed from them.
    pub from_form: bool,
    /// Held while the uploads are in memory (see [`UploadBudget`]).
    pub _budget: Option<UploadShare>,
}

/// The largest size a file of this request may have (a request extension set for the record
/// routes of a collection: its largest file field's limit). A file field that goes past it is cut
/// off as it is read, so an oversized upload is not held whole in memory; the check against the
/// field's own limit still gives its error.
#[derive(Debug, Clone, Copy)]
pub struct UploadCap(pub u64);

/// The request size limit in MB (`security.maxUploadMb`), as a request extension.
#[derive(Debug, Clone, Copy)]
pub struct UploadLimitMb(pub u32);

/// How many bytes of uploads may be held in memory at the same time, by all requests together:
/// 8 times the largest request, and at least 512 MB. A request's share grows with what has
/// arrived of its body and is kept while its uploads are in memory, so several large uploads at
/// once don't add up without end, and one that is only announced holds nothing.
///
/// When the budget is used up, one request at a time goes on past it, so that uploads that each
/// hold a part of it can't wait for each other: one more request's worth of memory at most. The
/// others wait, and one that can't go on in a minute is refused with 503.
///
/// Memory is the process's, so the budget is too, shared by every project: it follows the
/// largest `security.maxUploadMb` in use, growing when a larger one is set (in the settings, or
/// by another project). A lower setting limits each request (`http_policy`); the budget keeps
/// the room another project may still need.
pub struct UploadBudget;

/// The longest a request waits for more of [`UploadBudget`].
const BUDGET_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// What a permit of the budget stands for.
const BUDGET_UNIT: usize = 64 * 1024;

/// The permits of an upload budget (one per [`BUDGET_UNIT`]), how many there are in all, and
/// the one place past them.
struct Budget {
    permits: std::sync::Mutex<(Arc<Semaphore>, u32)>,
    past: Arc<Semaphore>,
}

impl Budget {
    fn new() -> Self {
        Self {
            permits: std::sync::Mutex::new((Arc::new(Semaphore::new(0)), 0)),
            past: Arc::new(Semaphore::new(1)),
        }
    }

    /// The semaphore, with room for requests of up to `limit_mb`, and its size.
    fn for_limit(&self, limit_mb: u32) -> (Arc<Semaphore>, u32) {
        let per_mb = ((1 << 20) / BUDGET_UNIT) as u32;
        let wanted = limit_mb
            .max(1)
            .saturating_mul(8)
            .max(512)
            .saturating_mul(per_mb);
        let mut budget = self.permits.lock().expect("upload budget");
        if wanted > budget.1 {
            budget.0.add_permits((wanted - budget.1) as usize);
            budget.1 = wanted;
        }
        (budget.0.clone(), budget.1)
    }

    fn share(&self, limit_mb: u32) -> UploadShare {
        let (permits, total) = self.for_limit(limit_mb);
        UploadShare(Arc::new(tokio::sync::Mutex::new(Share {
            permits,
            total,
            past: self.past.clone(),
            received: 0,
            held: None,
            over: None,
        })))
    }
}

impl UploadBudget {
    /// The share of one request, of at most `limit_mb`: nothing until bytes arrive.
    pub fn share(limit_mb: u32) -> UploadShare {
        static BUDGET: std::sync::OnceLock<Budget> = std::sync::OnceLock::new();
        BUDGET.get_or_init(Budget::new).share(limit_mb)
    }
}

/// A request's share of [`UploadBudget`], held until the last clone is dropped.
#[derive(Clone)]
pub struct UploadShare(Arc<tokio::sync::Mutex<Share>>);

struct Share {
    permits: Arc<Semaphore>,
    total: u32,
    past: Arc<Semaphore>,
    received: usize,
    held: Option<OwnedSemaphorePermit>,
    /// Set when this request is the one going on past the budget.
    over: Option<OwnedSemaphorePermit>,
}

/// The error of a body there was no room in [`UploadBudget`] for.
#[derive(Debug, thiserror::Error)]
#[error("too many uploads are being received")]
struct NoRoom;

impl Share {
    /// Takes room for `bytes` more, waiting for it if need be.
    async fn grow(&mut self, bytes: usize) -> Result<(), NoRoom> {
        self.received = self.received.saturating_add(bytes);
        if self.over.is_some() {
            return Ok(());
        }
        let held = self.held.as_ref().map_or(0, |h| h.num_permits());
        let wanted = self.received.div_ceil(BUDGET_UNIT).min(self.total as usize);
        let more = wanted.saturating_sub(held) as u32;
        if more == 0 {
            return Ok(());
        }
        let permit = match self.permits.clone().try_acquire_many_owned(more) {
            Ok(permit) => permit,
            Err(_) => {
                let waiting = async {
                    tokio::select! {
                        biased;
                        permit = self.permits.clone().acquire_many_owned(more) => {
                            (permit.ok(), None)
                        }
                        over = self.past.clone().acquire_owned() => (None, over.ok()),
                    }
                };
                match tokio::time::timeout(BUDGET_WAIT, waiting).await {
                    Ok((Some(permit), _)) => permit,
                    Ok((None, Some(over))) => {
                        self.over = Some(over);
                        return Ok(());
                    }
                    _ => return Err(NoRoom),
                }
            }
        };
        match &mut self.held {
            Some(held) => held.merge(permit),
            None => self.held = Some(permit),
        }
        Ok(())
    }
}

impl UploadShare {
    /// `body`, taking room for each part of it as it arrives, before it is handed on.
    pub(crate) fn follow(&self, body: Body) -> Body {
        let share = self.0.clone();
        Body::from_stream(body.into_data_stream().then(move |chunk| {
            let share = share.clone();
            async move {
                let chunk = chunk?;
                share
                    .lock()
                    .await
                    .grow(chunk.len())
                    .await
                    .map_err(axum::Error::new)?;
                Ok::<_, axum::Error>(chunk)
            }
        }))
    }
}

/// The largest file a request to the record routes of `c` may carry: the biggest limit of its
/// file fields (a field's own, or the default), or none when it has no file field.
pub fn upload_cap(c: &Collection, default_max_size: i64) -> Option<u64> {
    c.fields
        .iter()
        .filter_map(|f| match &f.kind {
            FieldKind::File(options) => Some(if options.max_size == 0 {
                match default_max_size {
                    0 => DEFAULT_MAX_SIZE,
                    n => n,
                }
            } else {
                options.max_size
            }),
            _ => None,
        })
        .max()
        .map(|n| n.max(0) as u64)
}

/// Reads one file of a multipart request. With a `cap`, a file larger than it is not held: what is
/// read past `cap + 1` bytes is read and dropped, so the file is still seen as too large (by the
/// check against its field's limit) without all of it being in memory.
async fn read_file(
    field: &mut axum::extract::multipart::Field<'_>,
    cap: Option<u64>,
) -> Result<Bytes, ApiError> {
    let fail = |e: MultipartError| body_error(&e, format!("Failed to read an upload: {e}"));
    let keep = cap.map_or(usize::MAX, |cap| cap.saturating_add(1) as usize);
    let mut data = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(fail)? {
        if data.len() < keep {
            let room = keep - data.len();
            data.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
    }
    Ok(Bytes::from(data))
}

/// The answer for a body that couldn't be read: 408 when the client was too slow to send it
/// (see [`crate::request_body`]), else 400 with `message`.
pub(crate) fn body_error(
    error: &(dyn std::error::Error + 'static),
    message: impl Into<String>,
) -> ApiError {
    if std::iter::successors(Some(error), |e| e.source()).any(|e| e.is::<NoRoom>()) {
        ApiError::unavailable(
            "Too many uploads are being received right now: try again in a moment.",
        )
    } else if crate::request_body::is_too_slow(error) {
        ApiError::new(
            StatusCode::REQUEST_TIMEOUT,
            "The request body arrived too slowly.",
        )
    } else {
        ApiError::bad_request(message)
    }
}

impl<S: Send + Sync> FromRequest<S> for RecordBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // a heavy write (see `http_policy::heavy_turn`)
        let gate = req.extensions().get::<WriteGate>().cloned();
        if let Some(gate) = &gate {
            gate.admit()?;
        }
        let body = Self::read(req, state).await?;
        if let Some(gate) = &gate {
            gate.take_turn().await?;
        }
        Ok(body)
    }
}

impl RecordBody {
    async fn read<S: Send + Sync>(req: Request, state: &S) -> Result<Self, ApiError> {
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if !content_type.starts_with("multipart/form-data") {
            let bytes = axum::body::to_bytes(req.into_body(), MAX_JSON_SIZE)
                .await
                .map_err(|e| body_error(&e, "The request body is too large."))?;
            if bytes.iter().all(u8::is_ascii_whitespace) {
                return Ok(Self {
                    data: Map::new(),
                    uploads: vec![],
                    empty_files: vec![],
                    from_form: false,
                    _budget: None,
                });
            }
            if !content_type.is_empty() && !content_type.starts_with("application/json") {
                return Err(ApiError::bad_request(
                    "Unsupported Content-Type, use application/json or multipart/form-data.",
                ));
            }
            return match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(data)) => Ok(Self {
                    data,
                    uploads: vec![],
                    empty_files: vec![],
                    from_form: false,
                    _budget: None,
                }),
                Ok(_) => Err(ApiError::bad_request(
                    "The request body must be a JSON object.",
                )),
                Err(e) => Err(ApiError::bad_request(format!("Invalid JSON body: {e}"))),
            };
        }

        // memory for the uploads: a share of the budget, and a cap on each file
        let cap = req.extensions().get::<UploadCap>().map(|c| c.0);
        let budget = req
            .extensions()
            .get::<UploadLimitMb>()
            .map(|limit| UploadBudget::share(limit.0));
        let req = match &budget {
            Some(share) => {
                let (parts, body) = req.into_parts();
                Request::from_parts(parts, share.follow(body))
            }
            None => req,
        };
        let mut multipart = Multipart::from_request(req, state)
            .await
            .map_err(|e| ApiError::bad_request(format!("Invalid multipart body: {e}")))?;
        let invalid = |e: MultipartError| body_error(&e, format!("Invalid multipart body: {e}"));
        let mut values: Vec<(String, String)> = Vec::new();
        let mut data = Map::new();
        let mut uploads = Vec::new();
        let mut empty_files = Vec::new();
        while let Some(mut field) = multipart.next_field().await.map_err(invalid)? {
            let key = field.name().unwrap_or_default().to_string();
            match field.file_name().map(str::to_string) {
                Some(original_name) => {
                    let data = read_file(&mut field, cap).await?;
                    // what a browser sends for a file input without a selection: an empty
                    // value, not a file
                    if original_name.is_empty() && data.is_empty() {
                        empty_files.push(key.clone());
                        values.push((key, String::new()));
                    } else {
                        uploads.push(Upload {
                            key,
                            original_name,
                            data,
                            staged: None,
                        });
                    }
                }
                None => {
                    let text = field
                        .text()
                        .await
                        .map_err(|e| body_error(&e, format!("Invalid form value: {e}")))?;
                    if key == "@jsonPayload" {
                        match serde_json::from_str::<Value>(&text) {
                            Ok(Value::Object(map)) => data.extend(map),
                            _ => {
                                return Err(ApiError::bad_request(
                                    "@jsonPayload must be a JSON object.",
                                ));
                            }
                        }
                    } else {
                        values.push((key, text));
                    }
                }
            }
        }
        // repeated keys become lists
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (key, value) in values {
            match grouped.iter_mut().find(|(k, _)| *k == key) {
                Some((_, list)) => list.push(value),
                None => grouped.push((key, vec![value])),
            }
        }
        for (key, mut list) in grouped {
            let value = if list.len() == 1 {
                Value::String(list.remove(0))
            } else {
                Value::Array(list.into_iter().map(Value::String).collect())
            };
            data.entry(key).or_insert(value);
        }
        Ok(Self {
            data,
            uploads,
            empty_files,
            from_form: true,
            _budget: budget,
        })
    }
}

impl RecordBody {
    /// Strings sent for JSON fields are decoded (see [`decode_json_strings`]).
    pub fn normalize_form_values(&mut self, c: &Collection) {
        decode_json_strings(c, &mut self.data, self.from_form);
    }
}

/// Decodes the strings of JSON that `body` sends for JSON fields. A form's values are all
/// strings: each that parses is decoded. In a JSON body, as in PocketBase, only one that starts
/// as a number, a quoted string, a list or an object does, or is `null`, `true` or `false`.
pub(super) fn decode_json_strings(c: &Collection, body: &mut Map<String, Value>, from_form: bool) {
    let looks_like_json = |s: &str| {
        matches!(s, "null" | "true" | "false")
            || s.starts_with(|first: char| first.is_ascii_digit() || "-\"[{".contains(first))
    };
    for field in &c.fields {
        if let FieldKind::Json(_) = field.kind
            && let Some(Value::String(s)) = body.get(&field.name)
            && (from_form || looks_like_json(s))
            && let Ok(parsed) = serde_json::from_str::<Value>(s)
        {
            body.insert(field.name.clone(), parsed);
        }
    }
}

// ---------------------------------------------------------------------------
// applying changes

pub struct NewFile {
    pub key: String,
    pub data: Bytes,
    /// The storage the file was written to (set when it is): a rollback removes it from there,
    /// also when the settings replaced the storage meanwhile (its writes under way are known to
    /// the one that started them).
    pub storage: Option<Arc<Storage>>,
    /// The file was stored before the write took its connection (see [`store_staged`]): the
    /// write only makes sure it is still there.
    pub staged: Option<Staged>,
}

/// Files to write before saving the record, and to delete after it's saved.
#[derive(Default)]
pub struct FilePlan {
    pub new: Vec<NewFile>,
    /// Names of files removed from the record (with their thumbnails).
    pub removed: Vec<String>,
}

/// Applies the body and uploads to the file fields of `values`. `current` holds the
/// stored values (empty when creating). The record id must already be in `values`.
pub fn apply(
    c: &Collection,
    values: &mut Values,
    current: &Values,
    body: &Map<String, Value>,
    uploads: Vec<Upload>,
    default_max_size: i64,
    errors: &mut Errors,
) -> FilePlan {
    let mut plan = FilePlan::default();
    let record_id = values
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut uploads_by_key: HashMap<String, Vec<Upload>> = HashMap::new();
    for upload in uploads {
        uploads_by_key
            .entry(upload.key.clone())
            .or_default()
            .push(upload);
    }

    for field in &c.fields {
        let FieldKind::File(options) = &field.kind else {
            continue;
        };
        let name = &field.name;
        let existing = values::as_strings(current.get(name).unwrap_or(&Value::Null));
        let mut list = existing.clone();

        let mut accept = |uploads: Vec<Upload>, errors: &mut Errors| -> Vec<String> {
            let max_size = if options.max_size == 0 {
                match default_max_size {
                    0 => DEFAULT_MAX_SIZE,
                    n => n,
                }
            } else {
                options.max_size
            };
            let mut names = Vec::new();
            for upload in uploads {
                if upload.data.len() as i64 > max_size {
                    errors.add(
                        name,
                        "validation_file_size_limit",
                        format!(
                            "Failed to upload {} - the maximum allowed file size is {max_size} bytes.",
                            upload.original_name
                        ),
                    );
                    continue;
                }
                let mime = detect_mime(&upload.data, &upload.original_name);
                if !options.mime_types.is_empty()
                    && !options
                        .mime_types
                        .iter()
                        .any(|m| m.eq_ignore_ascii_case(&mime))
                {
                    errors.add(
                        name,
                        "validation_invalid_mime_type",
                        format!(
                            "Failed to upload {:?} due to unsupported file type.",
                            upload.original_name
                        ),
                    );
                    continue;
                }
                // (a file stored for this record before the write keeps its name; one stored for
                // another, when a hook changed the id, is stored again under this one)
                let staged = upload
                    .staged
                    .filter(|s| s.record_id == record_id || s.failed.is_some());
                let stored = match &staged {
                    Some(staged) => staged.name.clone(),
                    None => normalize_name(&upload.original_name, &upload.data),
                };
                plan.new.push(NewFile {
                    storage: None,
                    key: file_key(&c.id, &record_id, &stored),
                    data: upload.data,
                    staged,
                });
                names.push(stored);
            }
            names
        };

        // `field`: kept names and/or replacement uploads
        let set_uploads = uploads_by_key.remove(name.as_str()).unwrap_or_default();
        if let Some(value) = body.get(name.as_str()) {
            list = named(value, &existing, name, errors);
        } else if !set_uploads.is_empty() {
            list.clear();
        }
        let added = accept(set_uploads, errors);
        list.extend(added);

        if let Some(value) = body.get(&format!("{name}-")) {
            let remove: HashSet<String> = values::as_strings(value).into_iter().collect();
            list.retain(|n| !remove.contains(n));
        }
        let appended = accept(
            uploads_by_key
                .remove(&format!("{name}+"))
                .unwrap_or_default(),
            errors,
        );
        list.extend(appended);
        let prepended = accept(
            uploads_by_key
                .remove(&format!("+{name}"))
                .unwrap_or_default(),
            errors,
        );
        list.splice(0..0, prepended);

        // a single field keeps the last: the others sent with it aren't stored
        if !field.is_multi() && list.len() > 1 {
            let dropped: HashSet<String> = list
                .drain(..list.len() - 1)
                .map(|name| file_key(&c.id, &record_id, &name))
                .collect();
            plan.new.retain(|file| !dropped.contains(&file.key));
        }

        plan.removed
            .extend(existing.iter().filter(|n| !list.contains(n)).cloned());
        let value = if field.is_multi() {
            Value::Array(list.into_iter().map(Value::String).collect())
        } else {
            Value::String(list.pop().unwrap_or_default())
        };
        values.insert(name.clone(), value);
    }
    plan
}

/// The files of the field that `value` names, in the order it names them (each once). An empty
/// value (`null`, `""`, `[]`) names none. Anything else that isn't one of `existing` is an
/// error: ignoring it would remove files the sender didn't mean to (a name that another write
/// replaced meanwhile, say).
fn named(value: &Value, existing: &[String], field: &str, errors: &mut Errors) -> Vec<String> {
    let items = match value {
        Value::Array(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut kept: Vec<String> = Vec::new();
    for item in items {
        match item {
            Value::Null => {}
            Value::String(name) if name.is_empty() => {}
            Value::String(name) if existing.contains(name) => {
                if !kept.contains(name) {
                    kept.push(name.clone());
                }
            }
            other => {
                let shown = other
                    .as_str()
                    .map_or_else(|| other.to_string(), String::from);
                errors.add(
                    field,
                    "validation_invalid_file",
                    format!("Invalid file {shown:?}: the record doesn't have it."),
                );
            }
        }
    }
    kept
}

/// Writes new files, each added to `written` before it is stored (so that a write that is
/// stopped midway, by a timeout, leaves every file it may have stored tracked); on failure, the
/// ones this call wrote are removed again.
pub async fn write(
    storage: &Arc<Storage>,
    plan: &mut FilePlan,
    written: &mut Vec<NewFile>,
) -> Result<(), ApiError> {
    let start = written.len();
    for file in std::mem::take(&mut plan.new) {
        if let Some(staged) = &file.staged {
            // stored before the write took its connection, and tracked since (see
            // `Ledger::claim_staged`). The record's file lock is held now: a removal of the
            // record's files that ran before it was taken may have taken this one (the record was
            // deleted, and made again with the same id), and it is stored again
            if let Some(err) = &staged.failed {
                let err = (**err).clone();
                discard_from(storage, written, start).await;
                return Err(err);
            }
            if staged.fresh_id {
                continue;
            }
            let storage = file.storage.as_ref().unwrap_or(storage);
            let stored = match storage.exists(&file.key).await {
                Ok(false) => storage.put(&file.key, file.data.clone()).await,
                other => other.map(|_| ()),
            };
            if let Err(err) = stored {
                discard_from(storage, written, start).await;
                return Err(ApiError::internal(err));
            }
            continue;
        }
        // (tracked before it is written: a write that is stopped may still have stored it)
        written.push(NewFile {
            storage: Some(storage.clone()),
            ..file
        });
        let file = &written[written.len() - 1];
        if let Err(err) = storage.put(&file.key, file.data.clone()).await {
            discard_from(storage, written, start).await;
            return Err(ApiError::internal(err));
        }
    }
    Ok(())
}

/// How many files of one write are stored at the same time before it takes its connection.
const STAGED_PUTS: usize = 4;

/// Stores the files of `plan` (named for a write that hasn't taken its connection yet, see
/// [`Staged`]) a few at a time, and returns them stored. On failure, what was stored is removed;
/// a call that is dropped midway (its client went away) removes it in a task of its own, as
/// [`HeldFiles`] does until they are handed over.
pub async fn store_staged(storage: &Arc<Storage>, plan: FilePlan) -> Result<HeldFiles, ApiError> {
    let mut held = HeldFiles {
        storage: Some(storage.clone()),
        files: plan
            .new
            .into_iter()
            .map(|file| NewFile {
                storage: Some(storage.clone()),
                ..file
            })
            .collect(),
    };
    // (all of them end before any is removed: one still under way could store its file after)
    let puts: Vec<_> = held
        .files
        .iter()
        .map(|file| {
            let (storage, key, data) = (storage.clone(), file.key.clone(), file.data.clone());
            async move { storage.put(&key, data).await }
        })
        .collect();
    let results: Vec<anyhow::Result<()>> = futures_util::stream::iter(puts)
        .buffer_unordered(STAGED_PUTS)
        .collect()
        .await;
    if let Some(err) = results.into_iter().find_map(Result::err) {
        discard_from(storage, &mut held.files, 0).await;
        return Err(ApiError::internal(err));
    }
    Ok(held)
}

/// Files stored for a write that doesn't track them yet (see [`store_staged`]): removed if they
/// are dropped before [`HeldFiles::hand_over`].
#[derive(Default)]
pub struct HeldFiles {
    storage: Option<Arc<Storage>>,
    files: Vec<NewFile>,
}

impl HeldFiles {
    /// The files, for the write to track from now on.
    pub fn hand_over(mut self) -> Vec<NewFile> {
        std::mem::take(&mut self.files)
    }
}

impl Drop for HeldFiles {
    fn drop(&mut self) {
        let Some(storage) = self.storage.clone() else {
            return;
        };
        if self.files.is_empty() {
            return;
        }
        let mut files = std::mem::take(&mut self.files);
        // (a runtime that is shutting down may cancel the task: the files of a request cut off
        // by a shutdown can stay, as those it was storing inside its transaction could before)
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { discard_from(&storage, &mut files, 0).await });
        }
    }
}

/// Removes the files of `written` from index `len` on, each one dropped from the list only
/// once it is deleted: a call that is stopped midway leaves the rest in it.
pub async fn discard_from(storage: &Storage, written: &mut Vec<NewFile>, len: usize) {
    while written.len() > len {
        if let Some(file) = written.last() {
            let storage = file.storage.as_deref().unwrap_or(storage);
            remove_or_note(storage, &file.key).await;
        }
        written.pop();
    }
}

/// Removes a file no record names. One that can't be removed is noted, for the cleanup to
/// record and try again (see [`record_unremoved`]).
async fn remove_or_note(storage: &Storage, key: &str) {
    if let Err(err) = storage.delete(key).await {
        tracing::warn!(key, error = %format!("{err:#}"), "failed to remove a file");
        note(&mut unremoved(), [(storage.describe(), key.to_string())]);
    }
}

/// The files that couldn't be removed, not yet recorded: (the storage, as
/// [`Storage::describe`] names it, and the key). The database may be what is failing, so they
/// are kept here until the next cleanup, [`MAX_UNREMOVED`] at most.
static UNREMOVED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
const MAX_UNREMOVED: usize = 10_000;

fn unremoved() -> std::sync::MutexGuard<'static, Vec<(String, String)>> {
    UNREMOVED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Adds `files` to the noted ones, as far as [`MAX_UNREMOVED`] goes.
fn note(noted: &mut Vec<(String, String)>, files: impl IntoIterator<Item = (String, String)>) {
    let room = MAX_UNREMOVED.saturating_sub(noted.len());
    noted.extend(files.into_iter().take(room));
}

/// Records the noted files of this installation among the removals the cleanup repeats (see
/// [`remove_pending`]).
async fn record_unremoved(core: &Core) {
    let place = core.storage().describe();
    let registry = core.registry();
    let ours: Vec<(String, String)> = {
        let mut all = unremoved();
        let (ours, others) = std::mem::take(&mut *all)
            .into_iter()
            // (the collections tell the installations sharing a process apart)
            .partition(|(storage, key)| {
                *storage == place
                    && key
                        .split('/')
                        .next()
                        .is_some_and(|c| registry.get(c).is_some())
            });
        *all = others;
        ours
    };
    if ours.is_empty() {
        return;
    }
    let removals: Vec<(&str, &str, Option<&str>)> = ours
        .iter()
        .filter_map(|(_, key)| {
            let mut parts = key.splitn(3, '/');
            Some((parts.next()?, parts.next()?, Some(parts.next()?)))
        })
        .collect();
    let recorded = async {
        let client = core.db().get().await?;
        note_removals(&client, &crate::ids::random_id(15), &removals).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(err) = recorded {
        tracing::warn!(error = %format!("{err:#}"), "failed to record the files left to remove");
        note(&mut unremoved(), ours);
    }
}

/// Removes written files after a failed save.
pub async fn discard(core: &Core, files: &[NewFile]) {
    for file in files {
        let current;
        let storage = match &file.storage {
            Some(storage) => storage,
            None => {
                current = core.storage();
                &current
            }
        };
        remove_or_note(storage, &file.key).await;
    }
}

/// Deletes the files removed from a record, after it's saved. False when one could not be
/// deleted (the ones that are already gone are). (The record is not read: the write that
/// replaced the files has just saved it without them. A row the cleanup runs is checked, see
/// [`remove_pending`].)
pub async fn remove_replaced(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    names: &[String],
) -> bool {
    let mut done = true;
    for name in names {
        if let Err(err) = delete_named(core, collection_id, record_id, name).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to delete a replaced file");
            done = false;
        }
    }
    done
}

/// Deletes a file of a record with its thumbnails.
async fn delete_named(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    name: &str,
) -> anyhow::Result<()> {
    let storage = core.storage();
    let file = storage
        .delete(&file_key(collection_id, record_id, name))
        .await;
    let thumbs = storage
        .delete_prefix(&thumbs_prefix(collection_id, record_id, name))
        .await;
    file.and(thumbs)
}

/// How many rows a statement of [`note_removals`] takes.
const REMOVALS_PER_STATEMENT: usize = 10_000;
/// How long (seconds) a recorded removal is left to the write that recorded it before the
/// cleanup takes it up.
const REMOVAL_GRACE_SECS: f64 = 60.0;
/// How long (seconds) the cleanup keeps a row of a collection the instance doesn't know.
const REMOVAL_UNKNOWN_SECS: f64 = 86_400.0;
/// How many recorded removals the cleanup reads at a time, how many it runs at once, and how
/// many reads one run makes at most.
const REMOVALS_PER_READ: i64 = 500;
const REMOVALS_AT_ONCE: usize = 4;
const READS_PER_RUN: usize = 20;

/// Records in `tx`, the transaction of the write, the files to remove once it commits: for each
/// `(collection id, record id, name)` the file, or with no name the folder of the record.
/// `batch` names the write (see [`forget_removals`]).
pub(crate) async fn note_removals(
    tx: &impl deadpool_postgres::GenericClient,
    batch: &str,
    removals: &[(&str, &str, Option<&str>)],
) -> Result<(), tokio_postgres::Error> {
    for chunk in removals.chunks(REMOVALS_PER_STATEMENT) {
        let collections: Vec<&str> = chunk.iter().map(|r| r.0).collect();
        let records: Vec<&str> = chunk.iter().map(|r| r.1).collect();
        let names: Vec<Option<&str>> = chunk.iter().map(|r| r.2).collect();
        tx.execute(
            "INSERT INTO _slonbase.file_removals (batch, collection_id, record_id, name)
             SELECT $1, * FROM unnest($2::text[], $3::text[], $4::text[])",
            &[&batch, &collections, &records, &names],
        )
        .await?;
    }
    Ok(())
}

/// Deletes the rows of the writes `batches`, whose files are removed (a row left is taken up
/// by [`remove_pending`]).
pub(crate) async fn forget_removals(core: &Core, batches: &[String]) {
    if batches.is_empty() {
        return;
    }
    let result = async {
        let client = core.db().get().await?;
        client
            .execute(
                "DELETE FROM _slonbase.file_removals WHERE batch = ANY($1)",
                &[&batches],
            )
            .await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(err) = result {
        tracing::warn!(error = %format!("{err:#}"), "failed to forget the recorded file removals");
    }
}

/// [`forget_removals`] for files recorded with a collection change: by name, as they are
/// removed. (A file that could not be removed keeps its row.)
async fn forget_removed(core: &Core, files: &[&crate::collections::store::RemovedFile]) {
    for files in files.chunks(REMOVALS_PER_STATEMENT) {
        let collections: Vec<&str> = files.iter().map(|f| f.collection_id.as_str()).collect();
        let records: Vec<&str> = files.iter().map(|f| f.record_id.as_str()).collect();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        let result = async {
            let client = core.db().get().await?;
            client
                .execute(
                    "DELETE FROM _slonbase.file_removals
                     WHERE (collection_id, record_id, name) IN
                           (SELECT * FROM unnest($1::text[], $2::text[], $3::text[]))",
                    &[&collections, &records, &names],
                )
                .await?;
            anyhow::Ok(())
        }
        .await;
        if let Err(err) = result {
            tracing::warn!(error = %format!("{err:#}"), "failed to forget the recorded file removals");
        }
    }
}

/// Removes the files recorded by writes that did not get to remove them themselves (they were
/// stopped after their commit, or the storage failed): the rows a minute old. (The age is that
/// of the insert, not of the commit: a write that runs longer than that may have its rows
/// taken here while it removes its files itself. The cleanup checks the record under its lock,
/// a file that is gone counts as removed, and a replaced file's name has a random part no
/// record can name again, so that does no harm.) A row goes once its files are
/// removed; one that fails stays for the next run, and so does one of a collection this
/// instance doesn't know (until it is a day old). What a record still names is kept, for a file
/// as for a folder. One run reads at most `READS_PER_RUN` batches of rows. No connection is
/// held while the storage is waited for, but by the removal from a record that has file
/// fields, which reads the record under its lock.
pub async fn remove_pending(core: &Core) {
    record_unremoved(core).await;
    let mut after = 0_i64;
    let (mut failed, mut unknown) = (0_usize, 0_usize);
    let mut first_error = None;
    let mut more = false;
    for read in 0..READS_PER_RUN {
        let rows = match pending_removals(core, after).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::debug!(error = %format!("{err:#}"), "failed to read the recorded file removals");
                return;
            }
        };
        let Some(last) = rows.last() else { break };
        after = last.0;
        let full = rows.len() as i64 == REMOVALS_PER_READ;
        let results: Vec<(i64, anyhow::Result<bool>, bool)> = futures_util::stream::iter(rows)
            .map(|(id, collection_id, record_id, name, stale)| async move {
                let removed =
                    remove_record_files(core, &collection_id, &record_id, name.as_deref()).await;
                (id, removed, stale)
            })
            .buffer_unordered(REMOVALS_AT_ONCE)
            .collect()
            .await;
        let mut done = Vec::new();
        for (id, result, stale) in results {
            match result {
                Ok(true) => done.push(id),
                // (a collection that isn't installed here yet: another run decides)
                Ok(false) if stale => done.push(id),
                Ok(false) => unknown += 1,
                Err(err) => {
                    failed += 1;
                    first_error.get_or_insert(format!("{err:#}"));
                }
            }
        }
        if !done.is_empty() {
            let result = async {
                let client = core.db().get().await?;
                client
                    .execute(
                        "DELETE FROM _slonbase.file_removals WHERE id = ANY($1)",
                        &[&done],
                    )
                    .await?;
                anyhow::Ok(())
            }
            .await;
            if let Err(err) = result {
                tracing::warn!(error = %format!("{err:#}"), "failed to forget the recorded file removals");
                return;
            }
        }
        if !full {
            break;
        }
        more = read + 1 == READS_PER_RUN;
    }
    if let Some(error) = first_error {
        tracing::warn!(
            failed,
            error = %error,
            "failed to remove recorded files, left for the next run"
        );
    }
    if unknown > 0 {
        tracing::debug!(
            unknown,
            "recorded file removals of collections not installed here"
        );
    }
    if more {
        tracing::debug!("more recorded file removals remain, left for the next run");
    }
}

/// The recorded removals after row `after` that have waited out their write: (row, collection
/// id, record id, file name or none for the record's folder, whether the row is old enough to
/// be dropped when its collection is unknown).
async fn pending_removals(
    core: &Core,
    after: i64,
) -> anyhow::Result<Vec<(i64, String, String, Option<String>, bool)>> {
    let client = core.db().get().await?;
    let rows = client
        .query(
            "SELECT id, collection_id, record_id, name,
                    created < now() - make_interval(secs => $4)
             FROM _slonbase.file_removals
             WHERE id > $1 AND created < now() - make_interval(secs => $2)
             ORDER BY id LIMIT $3",
            &[
                &after,
                &REMOVAL_GRACE_SECS,
                &REMOVALS_PER_READ,
                &REMOVAL_UNKNOWN_SECS,
            ],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect())
}

/// Takes, until `tx` ends, the lock of a record's files: a write takes it before it stores
/// files for the record, and [`remove_deleted`] while it reads what to keep and removes the
/// rest, so a removal can't take the files of a record made again with the same id meanwhile.
/// (Files stored before the write took its connection, see [`store_staged`], are looked for
/// once it holds the lock, and stored again if a removal took them: see [`write`].)
pub(crate) async fn lock_record_files(
    tx: &impl deadpool_postgres::GenericClient,
    collection_id: &str,
    record_id: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&format!("slonbase.files:{collection_id}/{record_id}")],
    )
    .await
    .map(|_| ())
}

/// Removes the files of deleted records (collection id, record id), except the ones a record
/// that is there now names (made again with the same id, or put back by SQL). What can't be
/// told is left: a collection the installed ones don't have yet, or a read that failed, removes
/// nothing. Each record is read and cleared under its lock (see [`lock_record_files`]): a write
/// that stores a file for it meanwhile is waited for, and its file kept. False when the files of
/// a record could not be removed.
pub(crate) async fn remove_deleted<'a>(
    core: &Core,
    records: impl IntoIterator<Item = &'a (String, String)>,
) -> bool {
    let mut done = true;
    let mut seen = HashSet::new();
    for (collection_id, record_id) in records {
        if !seen.insert((collection_id, record_id)) {
            continue;
        }
        // (a collection the registry doesn't have: the write deleted it, and its files go)
        if let Err(err) = remove_record_files(core, collection_id, record_id, None).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to delete record files");
            done = false;
        }
    }
    done
}

/// Removes the files of a record that no record names now: all of its folder, or with `only`
/// the file of that name (and its thumbnails). A record that has file fields is read under its
/// lock (see [`lock_record_files`]) and what it names is kept. False when the collection is not
/// in the registry (nothing is removed: it is not known what the record could name).
async fn remove_record_files(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    only: Option<&str>,
) -> anyhow::Result<bool> {
    let registry = core.registry();
    let Some(c) = registry.get(collection_id) else {
        return Ok(false);
    };
    let wanted: Vec<&crate::collections::model::Field> = c
        .fields
        .iter()
        .filter(|f| matches!(f.kind, FieldKind::File(_)))
        .collect();
    let prefix = record_prefix(collection_id, record_id);
    let storage = core.storage();
    // (no file field: no record names a file of its own, nothing to keep)
    if wanted.is_empty() {
        match only {
            Some(name) => delete_named(core, collection_id, record_id, name).await?,
            None => storage.delete_prefix(&prefix).await?,
        }
        return Ok(true);
    }
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    lock_record_files(&tx, collection_id, record_id).await?;
    let row = tx
        .query_opt(
            &format!(
                "SELECT {} FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = $1::text",
                store::select_list(&wanted),
                crate::collections::schema::table_ref(&c.name)
            ),
            &[&record_id],
        )
        .await?;
    let mut keep = Vec::new();
    if let Some(row) = &row {
        let values = store::row_values(&wanted, row)?;
        for field in &wanted {
            let names: Vec<&str> = match values.get(&field.name) {
                Some(Value::String(name)) => vec![name.as_str()],
                Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            keep.extend(
                names
                    .into_iter()
                    .filter(|name| !name.is_empty())
                    .map(|name| file_key(collection_id, record_id, name)),
            );
        }
    }
    match only {
        Some(name) => {
            if !keep.contains(&file_key(collection_id, record_id, name)) {
                delete_named(core, collection_id, record_id, name).await?;
            }
        }
        None => {
            // (not `delete_prefix`, also when nothing is kept: a write may be storing a file
            // for the record before it takes the lock, see `store_staged`)
            let keep: Vec<&str> = keep.iter().map(String::as_str).collect();
            storage.delete_prefix_except(&prefix, &keep).await?;
        }
    }
    tx.commit().await?;
    Ok(true)
}

/// Deletes the files (and thumbnails) of file fields removed from their collections.
pub async fn remove_field_files(core: &Core, files: &[crate::collections::store::RemovedFile]) {
    let mut removed = Vec::new();
    for file in files {
        let names = std::slice::from_ref(&file.name);
        if remove_replaced(core, &file.collection_id, &file.record_id, names).await {
            removed.push(file);
        }
    }
    forget_removed(core, &removed).await;
    if !files.is_empty() {
        tracing::info!(
            files = files.len(),
            "deleted the files of removed file fields"
        );
    }
}

// ---------------------------------------------------------------------------
// thumbnails

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crop {
    Center,
    Top,
    Bottom,
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbSize {
    width: u32,
    height: u32,
    crop: Crop,
}

impl ThumbSize {
    pub fn parse(raw: &str) -> Option<Self> {
        let (dims, crop) = match raw.chars().last()? {
            't' => (&raw[..raw.len() - 1], Crop::Top),
            'b' => (&raw[..raw.len() - 1], Crop::Bottom),
            'f' => (&raw[..raw.len() - 1], Crop::Fit),
            _ => (raw, Crop::Center),
        };
        let (w, h) = dims.split_once('x')?;
        let (width, height): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
        if (width == 0 && height == 0) || width > 4000 || height > 4000 {
            return None;
        }
        if (width == 0 || height == 0) && crop != Crop::Center {
            return None;
        }
        Some(Self {
            width,
            height,
            crop,
        })
    }
}

/// How far a source is reduced before the final resize: twice the size that resize needs, by
/// averaging (fast). A photo of 48 megapixels was resized to a thumbnail by Lanczos alone in
/// about 0.9 s; averaged down first and then resized, it takes about a tenth of that, and the
/// result is as sharp, since the filter still has twice the pixels it needs.
fn pre_shrink(img: DynamicImage, size: ThumbSize, swapped: bool) -> DynamicImage {
    // the size the picture will have (a turned one has its sides swapped)
    let (w, h) = if swapped {
        (img.height(), img.width())
    } else {
        (img.width(), img.height())
    };
    let scale = match (size.width, size.height, size.crop) {
        (0, ht, _) => ht as f64 / h as f64,
        (wt, 0, _) => wt as f64 / w as f64,
        (wt, ht, Crop::Fit) => f64::min(wt as f64 / w as f64, ht as f64 / h as f64),
        (wt, ht, _) => f64::max(wt as f64 / w as f64, ht as f64 / h as f64),
    };
    let keep = scale * 2.0;
    if keep >= 1.0 {
        return img;
    }
    let nw = ((img.width() as f64 * keep).ceil() as u32).max(1);
    let nh = ((img.height() as f64 * keep).ceil() as u32).max(1);
    img.thumbnail_exact(nw, nh)
}

/// What a thumbnail is saved as, from what the picture was: a JPEG stays one, a GIF stays one
/// (the first frame), a PNG stays one, and a WebP becomes a JPEG unless it has transparency
/// (when it becomes a PNG): a photograph as a PNG is ten times as large, and a list of
/// thumbnails is what a mobile client downloads.
fn thumb_format(source: image::ImageFormat, thumb: &DynamicImage) -> image::ImageFormat {
    use image::ImageFormat;
    match source {
        ImageFormat::Jpeg | ImageFormat::Gif => source,
        ImageFormat::WebP
            if !thumb.color().has_alpha() || thumb.to_rgba8().pixels().all(|p| p[3] == 255) =>
        {
            ImageFormat::Jpeg
        }
        _ => ImageFormat::Png,
    }
}

/// The quality of a thumbnail saved as a JPEG: a visible detail at the size of a thumbnail
/// costs little (a 100x100 one is about 2 KB).
const THUMB_JPEG_QUALITY: u8 = 82;

fn make_thumb(data: &[u8], size: ThumbSize) -> anyhow::Result<Vec<u8>> {
    use image::{ImageDecoder, ImageFormat, ImageReader, Limits, imageops::FilterType};
    use std::io::Cursor;

    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    // protect against decompression bombs
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 << 20);
    reader.limits(limits);
    let format = reader.format().unwrap_or(ImageFormat::Png);
    let mut decoder = reader.into_decoder()?;
    // a photo from a phone is stored as the sensor saw it and says in its metadata how to turn it
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder)?;
    use image::metadata::Orientation as O;
    let swapped = matches!(
        orientation,
        O::Rotate90 | O::Rotate270 | O::Rotate90FlipH | O::Rotate270FlipH
    );
    let mut img = pre_shrink(img, size, swapped);
    img.apply_orientation(orientation);
    let (w, h) = (size.width, size.height);

    let thumb = match (w, h, size.crop) {
        (0, h, _) => img.resize(u32::MAX, h, FilterType::Lanczos3),
        (w, 0, _) => img.resize(w, u32::MAX, FilterType::Lanczos3),
        // (like PocketBase, a picture that fits already isn't enlarged)
        (w, h, Crop::Fit) if img.width() <= w && img.height() <= h => img,
        (w, h, Crop::Fit) => img.resize(w, h, FilterType::Lanczos3),
        (w, h, Crop::Center) => img.resize_to_fill(w, h, FilterType::Lanczos3),
        (w, h, crop) => {
            // cover the box, then crop from the top or the bottom
            let scale = f64::max(
                w as f64 / img.width() as f64,
                h as f64 / img.height() as f64,
            );
            let scaled = img.resize_exact(
                ((img.width() as f64 * scale).ceil() as u32).max(w),
                ((img.height() as f64 * scale).ceil() as u32).max(h),
                FilterType::Lanczos3,
            );
            let x = (scaled.width() - w) / 2;
            let y = if crop == Crop::Top {
                0
            } else {
                scaled.height() - h
            };
            scaled.crop_imm(x, y, w, h)
        }
    };

    let out_format = thumb_format(format, &thumb);
    let mut out = Cursor::new(Vec::new());
    if out_format == ImageFormat::Jpeg {
        let encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, THUMB_JPEG_QUALITY);
        thumb.to_rgb8().write_with_encoder(encoder)?;
    } else {
        thumb.write_to(&mut out, out_format)?;
    }
    Ok(out.into_inner())
}

// ---------------------------------------------------------------------------
// serving

/// The collection and record that store `filename` of view record `record_id`, as
/// PocketBase finds them: the view's file field is a copy of a collection's file field, and
/// the file is in that collection's record with the view record's id, or else in the one whose
/// field holds that file name. (The view record, its rule and the file name in its field are
/// checked by the caller.)
async fn view_file_owner(
    core: &Core,
    client: &mut deadpool_postgres::Client,
    view: &Collection,
    field: &str,
    record_id: &str,
    filename: &str,
) -> Result<Option<(String, String)>, ApiError> {
    let generation = core.registry_generation();
    let key = (view.id.clone(), field.to_string());
    let cached = core
        .view_file_sources
        .lock()
        .expect("view files lock")
        .get(&key)
        .filter(|(at, _)| *at == generation)
        .map(|(_, source)| source.clone());
    let source = match cached {
        Some(source) => source,
        None => {
            let source = crate::collections::view::field_source(client, view, field)
                .await
                .map_err(|e| ApiError::internal(anyhow::anyhow!(e)))?;
            let mut cache = core.view_file_sources.lock().expect("view files lock");
            if cache.len() > 1024 {
                cache.clear();
            }
            cache.insert(key, (generation, source.clone()));
            source
        }
    };
    let Some((collection_id, column)) = source else {
        return Ok(None);
    };
    let registry = core.registry();
    let Some(source) = registry.by_id(&collection_id) else {
        return Ok(None);
    };
    let Some(source_field) = source
        .fields
        .iter()
        .find(|f| f.name == column && matches!(f.kind, FieldKind::File(_)))
    else {
        return Ok(None);
    };
    let holds = match source_field.storage() {
        crate::collections::model::Storage::Multi => {
            format!("{ALIAS}.{} ? $1", crate::filter::quote_ident(&column))
        }
        _ => format!("{ALIAS}.{} = $1", crate::filter::quote_ident(&column)),
    };
    let sql = format!(
        "SELECT {ALIAS}.\"id\" FROM {} {ALIAS} WHERE {holds} ORDER BY ({ALIAS}.\"id\" = $2) DESC LIMIT 1",
        table_ref(&source.name)
    );
    let row = client
        .query_opt(&sql, &[&filename, &record_id])
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    Ok(row.map(|r| (source.id.clone(), r.get(0))))
}

/// `GET /api/files/{collection}/{recordId}/{filename}` with optional `thumb`, `token`
/// and `download` query parameters.
pub async fn serve(
    state: State<Arc<App>>,
    path: Path<(String, String, String)>,
    query: Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    client_ip: Option<axum::Extension<crate::guard::ClientIp>>,
) -> Result<Response, ApiError> {
    let mut response = serve_file(state, path, query, headers, client_ip).await?;
    // a stored file is the client's file as it is, even when it is JSON: `fields` is for the API's
    // own answers, and applying it would read the whole file into memory and change it
    response.extensions_mut().insert(crate::picker::Picked);
    Ok(response)
}

async fn serve_file(
    State(app): State<Arc<App>>,
    Path((collection, record_id, filename)): Path<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    client_ip: Option<axum::Extension<crate::guard::ClientIp>>,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = core
        .registry()
        .get(&collection)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    if !valid_name(&filename) {
        return Err(ApiError::not_found());
    }
    let mut client = core.db().get().await?;
    let record = store::find_by_id(&client, &c, &record_id)
        .await
        .map_err(|e| ApiError::internal(e.into()))?
        .ok_or_else(ApiError::not_found)?;
    let field = file_field_with(&c, &record, &filename).ok_or_else(ApiError::not_found)?;
    let protected = matches!(&field.kind, FieldKind::File(o) if o.protected);

    if protected {
        let token = query.get("token").map(String::as_str).unwrap_or_default();
        let mut auth = if token.is_empty() {
            RequestAuth::default()
        } else {
            try_authenticate_as(&core, token, TokenType::File).await?
        };
        // a superuser's file token from outside the superuser IPs counts as a guest's
        let ip = client_ip.and_then(|e| e.0.0);
        if auth.is_superuser()
            && !crate::guard::superuser_ip_allowed(&core.settings().superuser_ips, ip)
        {
            auth = RequestAuth::default();
        }
        // the request as the rules of a view see it, with the file token's account
        let mut request = crate::records::api::request_info(
            &axum::http::Method::GET,
            &query,
            &headers,
            None,
            &auth,
            &core.registry(),
        );
        request.context = RequestContext::ProtectedFile;
        let mut params = Params::default();
        let id_param = params.push(record_id.clone());
        let allowed = match rule_sql(&c, RuleAction::View, &auth, &request, &mut params) {
            Err(_) => false,
            Ok(None) => true,
            Ok(Some(rule)) => client
                .query_text_opt(
                    &format!(
                        "SELECT 1 FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {id_param} AND {rule}",
                        table_ref(&c.name)
                    ),
                    &params,
                )
                .await
                .map_err(|e| ApiError::internal(e.into()))?
                .is_some(),
        };
        if !allowed {
            return Err(ApiError::not_found());
        }
    }
    // a view record's files are its source record's
    let (owner_collection, owner_record) = if c.is_view() {
        view_file_owner(&core, &mut client, &c, &field.name, &record_id, &filename)
            .await?
            .ok_or_else(ApiError::not_found)?
    } else {
        (c.id.clone(), record_id.clone())
    };
    drop(client);

    let original_key = file_key(&owner_collection, &owner_record, &filename);
    let mut served_key = original_key.clone();
    let mut served_name = filename.clone();
    let mut thumb_error = Value::Null;

    // why a thumbnail asked for was not served (the original is), for the client to read in
    // `X-Thumb-Error`; the hooks get PocketBase's message
    let mut thumb_reason: Option<String> = None;
    if let Some(thumb) = query.get("thumb").filter(|t| !t.is_empty()) {
        let declared = match &field.kind {
            FieldKind::File(o) => Some(o),
            _ => None,
        };
        let allowed = declared.is_some_and(|o| thumb == DEFAULT_THUMB || o.thumbs.contains(thumb));
        thumb_reason = if !core.settings().files.thumbs {
            Some("thumbnails are turned off in the settings".to_string())
        } else if let Some(size) = ThumbSize::parse(thumb) {
            if !allowed {
                let mut sizes = vec![DEFAULT_THUMB.to_string()];
                sizes.extend(
                    declared
                        .into_iter()
                        .flat_map(|o| o.thumbs.iter().filter(|t| *t != DEFAULT_THUMB).cloned()),
                );
                Some(format!(
                    "the size {thumb:?} is not one of this field's thumbs ({})",
                    sizes.join(", ")
                ))
            } else {
                match ensure_thumb(
                    &core,
                    &owner_collection,
                    &owner_record,
                    &filename,
                    thumb,
                    size,
                )
                .await?
                {
                    Ok(key) => {
                        served_key = key;
                        served_name = format!("{thumb}_{filename}");
                        None
                    }
                    Err(reason) => Some(reason),
                }
            }
        } else {
            Some(format!(
                "{thumb:?} is not a size (like 100x100, 0x300 or 200x100t)"
            ))
        };
        if served_key == original_key {
            // PocketBase's message; the original file is served instead
            thumb_error = Value::String(format!(
                "the thumb size {thumb:?} or the original file format are not supported"
            ));
        }
    }

    let hook = &core.hooks.on_file_download_request;
    if hook.has_handlers(Some(&c)) {
        let auth = client_auth(&core, &query, &headers).await?;
        let mut public = record.clone();
        for f in c.fields.iter().filter(|f| f.is_secret()) {
            public.remove(&f.name);
        }
        let e = DataEvent {
            core: core.clone(),
            collection: Some(c.clone()),
            request: Some(Arc::new(crate::records::api::request_info(
                &axum::http::Method::GET,
                &query,
                &headers,
                None,
                &auth,
                &core.registry(),
            ))),
            auth,
            data: crate::hooks::data([
                ("record", store::record_json(&c, public)),
                (
                    "fileField",
                    serde_json::to_value(field).unwrap_or(Value::Null),
                ),
                ("servedPath", served_key.clone().into()),
                ("servedName", served_name.clone().into()),
                ("thumbError", thumb_error),
            ]),
            response: None,
        };
        let served = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let e = {
            let served = served.clone();
            hook.trigger(Some(&c), e, move |e| async move {
                served.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(e)
            })
            .await?
        };
        if let Some(response) = e.response {
            return Ok(response);
        }
        if !served.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(StatusCode::OK.into_response());
        }
        served_key = e.str("servedPath").to_string();
        served_name = e.str("servedName").to_string();
        if served_key.is_empty() || served_name.is_empty() {
            return Err(ApiError::not_found());
        }
    }

    let storage = core.storage();
    let download = query
        .get("download")
        .is_some_and(|v| crate::picker::go_parse_bool(v));
    if core.settings().s3.presigned_downloads {
        if let Some(client) = storage.s3_client() {
            let mut response = presigned_redirect(
                &storage,
                client,
                &served_key,
                &served_name,
                download,
                protected,
            )
            .await?;
            if let Some(reason) = &thumb_reason {
                set_thumb_error(response.headers_mut(), reason);
            }
            return Ok(response);
        }
    }
    // a single byte range (media players, resumed downloads); several ranges, or If-Range
    // (files have no validators to compare), get the whole file
    let wanted = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| !headers.contains_key(header::IF_RANGE))
        .and_then(parse_range);
    let mut partial: Option<(u64, u64, u64)> = None;
    if let Some(wanted) = wanted {
        let total = storage
            .size(&served_key)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(ApiError::not_found)?;
        match wanted.resolve(total) {
            Some((start, end)) => partial = Some((start, end, total)),
            None => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                return Ok(response);
            }
        }
    }

    let object = match partial {
        Some((start, end, _)) => storage.open_range(&served_key, start, end).await,
        None => storage.open(&served_key).await,
    }
    .map_err(ApiError::internal)?
    .ok_or_else(ApiError::not_found)?;
    // (a range is as long as it says; a server that didn't give a length is answered without
    // one rather than with a length of 0)
    let size = object
        .size
        .or(partial.map(|(start, end, _)| end - start + 1));
    // fused: the head may already have read to the end
    let mut stream = object.stream.fuse();
    // the type comes from the file's first bytes, also for a range
    let mut head = Vec::new();
    // (for any range, so the type doesn't depend on how much of the start it covers)
    let content_type = if partial.is_some() {
        let mut first = Vec::new();
        if let Ok(Some(object)) = storage.open_range(&served_key, 0, SNIFF_BYTES - 1).await {
            let mut chunks = object.stream;
            while let Some(Ok(chunk)) = chunks.next().await {
                first.extend_from_slice(&chunk);
            }
        }
        detect_mime(&first, &served_name)
    } else {
        while head.len() < SNIFF_BYTES as usize {
            match stream.next().await {
                Some(chunk) => {
                    head.extend_from_slice(&chunk.map_err(|e| ApiError::internal(e.into()))?)
                }
                None => break,
            }
        }
        detect_mime(&head, &served_name)
    };

    let disposition = disposition(&content_type, download);
    let stream =
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(head)) })
            .chain(stream);

    let mut response = Body::from_stream(stream).into_response();
    if let Some((start, end, total)) = partial {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
            response.headers_mut().insert(header::CONTENT_RANGE, v);
        }
    }
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let set = |headers: &mut axum::http::HeaderMap, name, value: String| {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    };
    set(headers, header::CONTENT_TYPE, content_type);
    if let Some(size) = size {
        set(headers, header::CONTENT_LENGTH, size.to_string());
    }
    set(
        headers,
        header::CONTENT_DISPOSITION,
        format!("{disposition}; filename={served_name:?}"),
    );
    set(
        headers,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox".into(),
    );
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    // (an app on another site may show the file: it is readable to scripts by CORS already, and
    // a page that isolates itself (COEP) refuses what doesn't say so)
    set(
        headers,
        header::HeaderName::from_static("cross-origin-resource-policy"),
        "cross-origin".into(),
    );
    if let Some(reason) = &thumb_reason {
        set_thumb_error(headers, reason);
    }
    set(
        headers,
        header::CACHE_CONTROL,
        cache_control(protected).into(),
    );
    Ok(response)
}

/// Says in `X-Thumb-Error` why the original is served for a thumbnail that was asked for (the
/// status is `200` as PocketBase's is, so a client can't otherwise tell).
fn set_thumb_error(headers: &mut axum::http::HeaderMap, reason: &str) {
    // a header holds visible ASCII
    let reason: String = reason
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                ' '
            }
        })
        .collect();
    if let Ok(v) = HeaderValue::from_str(&reason) {
        headers.insert(header::HeaderName::from_static("x-thumb-error"), v);
    }
}

/// `inline` for the types browsers may show ([`INLINE`]), unless a download was asked for.
fn disposition(content_type: &str, download: bool) -> &'static str {
    if !download && INLINE.contains(&content_type) {
        "inline"
    } else {
        "attachment"
    }
}

fn cache_control(protected: bool) -> &'static str {
    if protected {
        "private, no-store"
    } else {
        "max-age=2592000, stale-while-revalidate=86400"
    }
}

/// Answers a download with a redirect to a presigned URL of the bucket (the
/// `presignedDownloads` setting), signed with the type, disposition and caching the file
/// would be served with. Public files get a URL signed at the start of the hour and valid
/// for two, so it stays the same for an hour and browsers can cache the download; protected
/// files a URL valid for five minutes at most, never cached.
async fn presigned_redirect(
    storage: &crate::storage::Storage,
    client: &crate::s3::Client,
    key: &str,
    name: &str,
    download: bool,
    protected: bool,
) -> Result<Response, ApiError> {
    // the type comes from the file's first bytes, as when serving it (and a missing file
    // is a 404 here, not at the bucket)
    let first = match storage.open_range(key, 0, SNIFF_BYTES - 1).await {
        Ok(Some(object)) => {
            let mut first = Vec::new();
            let mut chunks = object.stream;
            while let Some(chunk) = chunks.next().await {
                first.extend_from_slice(&chunk.map_err(|e| ApiError::internal(e.into()))?);
            }
            first
        }
        Ok(None) => return Err(ApiError::not_found()),
        // an empty file has no byte to read a range of
        Err(err) => match storage.size(key).await.map_err(ApiError::internal)? {
            Some(0) => Vec::new(),
            Some(_) => return Err(ApiError::internal(err)),
            None => return Err(ApiError::not_found()),
        },
    };
    let content_type = detect_mime(&first, name);
    let disposition = format!(
        "{}; filename={name:?}",
        disposition(&content_type, download)
    );
    let now = chrono::Utc::now().timestamp();
    let (signed_at, expires) = if protected {
        (now - now % 60, 5 * 60)
    } else {
        (now - now % 3600, 2 * 3600)
    };
    let signed_at = chrono::DateTime::from_timestamp(signed_at, 0).expect("a valid time");
    let url = client.presign_get(
        key,
        &signed_at,
        expires,
        &[
            ("response-cache-control", cache_control(protected)),
            ("response-content-disposition", &disposition),
            ("response-content-type", &content_type),
        ],
    );
    let mut response = StatusCode::FOUND.into_response();
    let headers = response.headers_mut();
    if let Ok(location) = HeaderValue::from_str(&url) {
        headers.insert(header::LOCATION, location);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if protected {
            "private, no-store"
        } else {
            "max-age=600"
        }),
    );
    Ok(response)
}

/// Bytes read to detect a file's type.
const SNIFF_BYTES: u64 = 8192;

/// A requested byte range: `start-end`, `start-` or `-suffix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange {
    From(u64, Option<u64>),
    Last(u64),
}

impl ByteRange {
    /// The inclusive range within a file of `total` bytes, or `None` when it can't be served.
    fn resolve(self, total: u64) -> Option<(u64, u64)> {
        if total == 0 {
            return None;
        }
        match self {
            Self::From(start, end) => {
                if start >= total {
                    return None;
                }
                let end = end.unwrap_or(total - 1).min(total - 1);
                (end >= start).then_some((start, end))
            }
            Self::Last(0) => None,
            Self::Last(n) => Some((total.saturating_sub(n), total - 1)),
        }
    }
}

/// A `Range` header with one byte range (several ranges are served as the whole file).
fn parse_range(raw: &str) -> Option<ByteRange> {
    let spec = raw.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    let number = |s: &str| -> Option<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    if start.is_empty() {
        return number(end).map(ByteRange::Last);
    }
    let start = number(start)?;
    if end.is_empty() {
        return Some(ByteRange::From(start, None));
    }
    let end = number(end)?;
    (end >= start).then_some(ByteRange::From(start, Some(end)))
}

fn file_field_with<'c>(c: &'c Collection, record: &Values, filename: &str) -> Option<&'c Field> {
    c.fields.iter().find(|f| {
        matches!(f.kind, FieldKind::File(_))
            && values::as_strings(record.get(&f.name).unwrap_or(&Value::Null))
                .iter()
                .any(|n| n == filename)
    })
}

/// How many thumbnails may be generated at once: a few, by the number of CPUs.
fn thumb_permits() -> &'static tokio::sync::Semaphore {
    static PERMITS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    PERMITS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        tokio::sync::Semaphore::new(cpus.clamp(2, 4))
    })
}

type Flights = std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

/// The thumbnails being made, by key: requests for one that is not there yet (a page of a
/// client app asks for the same one many times at once) wait for the first to make it, instead
/// of each decoding the same image.
fn thumb_flights() -> &'static Flights {
    static FLIGHTS: std::sync::OnceLock<Flights> = std::sync::OnceLock::new();
    FLIGHTS.get_or_init(Default::default)
}

/// Returns the thumbnail's key, generating it on first use, or why there is none (a file that
/// isn't an image of a type that can be resized, or one that can't be read): the original is
/// served then.
async fn ensure_thumb(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    filename: &str,
    raw_size: &str,
    size: ThumbSize,
) -> Result<Result<String, String>, ApiError> {
    let key = thumb_key(collection_id, record_id, filename, raw_size);
    let exists = || async {
        core.storage()
            .exists(&key)
            .await
            .map_err(ApiError::internal)
    };
    if exists().await? {
        return Ok(Ok(key));
    }
    // (dropped when this request is done or gone: a client that disconnects drops the request
    // wherever it is waiting)
    let entry = FlightEntry::join(&key);
    let flight = entry
        .flight
        .as_ref()
        .expect("held until the entry is dropped");
    let _turn = flight.lock().await;
    make_missing_thumb(core, collection_id, record_id, filename, &key, size).await
}

/// A request's place in the line for a thumbnail being made. The map's entry goes when the
/// last request that waits for it is done with it, or dropped.
struct FlightEntry {
    key: String,
    flight: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl FlightEntry {
    fn join(key: &str) -> Self {
        let flight = thumb_flights()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone();
        Self {
            key: key.to_string(),
            flight: Some(flight),
        }
    }
}

impl Drop for FlightEntry {
    fn drop(&mut self) {
        let mut flights = thumb_flights().lock().unwrap_or_else(|e| e.into_inner());
        // This request's reference goes while the map is locked, so requests finishing together
        // cannot each see the other's reference and leave the entry behind.
        drop(self.flight.take());
        // Only the map's copy left: no other request waits.
        if flights
            .get(&self.key)
            .is_some_and(|flight| Arc::strong_count(flight) == 1)
        {
            flights.remove(&self.key);
        }
    }
}

/// The thumbnails made since [`track_thumbs_made`], by key, for tests that check a thumbnail
/// is made once however many ask for it. Off (and free) otherwise.
static THUMBS_MADE: std::sync::Mutex<Option<HashMap<String, u32>>> = std::sync::Mutex::new(None);

#[doc(hidden)]
pub fn track_thumbs_made() {
    *THUMBS_MADE.lock().unwrap_or_else(|e| e.into_inner()) = Some(HashMap::new());
}

/// How many thumbnails whose key ends with `suffix` were made since [`track_thumbs_made`].
#[doc(hidden)]
pub fn thumbs_made(suffix: &str) -> u32 {
    THUMBS_MADE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |made| {
            made.iter()
                .filter(|(key, _)| key.ends_with(suffix))
                .map(|(_, n)| n)
                .sum()
        })
}

/// The largest image (in bytes, as stored) a thumbnail is made of; a larger one is served as it is.
const MAX_THUMB_SOURCE: u64 = 100 << 20;

/// Thumbnails that can't be made (a document, a corrupt or enormous image), by the file's key and
/// with the reason, so a request for one again isn't another read of the file. Bounded: it is
/// emptied when it is full (a client can name files, but not make more of them than exist).
static NOT_THUMBABLE: std::sync::Mutex<Option<HashMap<String, String>>> =
    std::sync::Mutex::new(None);
const MAX_NOT_THUMBABLE: usize = 4096;

fn not_thumbable(key: &str) -> Option<String> {
    NOT_THUMBABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(key).cloned())
}

fn remember_not_thumbable(key: &str, reason: String) -> String {
    let mut cache = NOT_THUMBABLE.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_NOT_THUMBABLE {
        map.clear();
    }
    map.insert(key.to_string(), reason.clone());
    reason
}

/// Whether a record's file is still there, looked at under the record's file lock: a removal of
/// the record's files that is under way (see [`remove_deleted`]) has ended then.
async fn still_stored(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    key: &str,
) -> Result<bool, ApiError> {
    let mut client = core.db().get().await?;
    let tx = client.transaction().await?;
    lock_record_files(&tx, collection_id, record_id).await?;
    let stored = core
        .storage()
        .exists(key)
        .await
        .map_err(ApiError::internal)?;
    tx.commit().await?;
    Ok(stored)
}

async fn make_missing_thumb(
    core: &Core,
    collection_id: &str,
    record_id: &str,
    filename: &str,
    key: &str,
    size: ThumbSize,
) -> Result<Result<String, String>, ApiError> {
    // another request may have made it while this one waited its turn
    if core
        .storage()
        .exists(key)
        .await
        .map_err(ApiError::internal)?
    {
        return Ok(Ok(key.to_string()));
    }
    // (a file that can't be resized can't be at any size: remembered by the file, not the size)
    let original_key = file_key(collection_id, record_id, filename);
    if let Some(reason) = not_thumbable(&original_key) {
        return Ok(Err(reason));
    }
    // what the file is comes from its first bytes, and how large it is from the storage, before
    // a permit is taken or the file is read: a request for a thumbnail of a file that can't have
    // one (a document, an enormous file) costs a short read, however many are sent
    let mut head_error = None;
    let head = match core
        .storage()
        .open_range(&original_key, 0, SNIFF_BYTES - 1)
        .await
    {
        Ok(Some(object)) => {
            let size = object.size;
            let mut head = Vec::new();
            let mut chunks = object.stream;
            while let Some(chunk) = chunks.next().await {
                head.extend_from_slice(&chunk.map_err(|e| ApiError::internal(e.into()))?);
            }
            Some((head, size))
        }
        Ok(None) => return Ok(Err("the file was not found".into())),
        // (an empty file has no byte to read a range of: it is no image, which is checked below
        // once the size is known; any other failure is the storage's, not the file's)
        Err(e) => {
            head_error = Some(e);
            None
        }
    };
    let total = core
        .storage()
        .size(&original_key)
        .await
        .map_err(ApiError::internal)?;
    let Some(total) = total else {
        return Ok(Err("the file was not found".into()));
    };
    if let Some(e) = head_error {
        if total > 0 {
            // not remembered as an unsupported file: the storage may answer next time
            return Err(ApiError::internal(e));
        }
    }
    let mime = detect_mime(
        head.as_ref().map(|(h, _)| h.as_slice()).unwrap_or_default(),
        filename,
    );
    if !THUMBABLE.contains(&mime.as_str()) {
        return Ok(Err(remember_not_thumbable(
            &original_key,
            format!("{mime} files can't be resized (PNG, JPEG, GIF and WebP images can)"),
        )));
    }
    if total > MAX_THUMB_SOURCE {
        return Ok(Err(remember_not_thumbable(
            &original_key,
            "the image is too large to be resized".into(),
        )));
    }
    // decoding an image can take hundreds of megabytes: a few at a time, so parallel
    // requests can't exhaust the memory
    let _permit = thumb_permits()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    let Some(original) = core
        .storage()
        .read(&original_key)
        .await
        .map_err(ApiError::internal)?
    else {
        return Ok(Err("the file was not found".into()));
    };
    if let Some(made) = THUMBS_MADE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        *made.entry(key.to_string()).or_default() += 1;
    }
    let thumb = tokio::task::spawn_blocking(move || make_thumb(&original, size))
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    match thumb {
        Ok(data) => {
            core.storage()
                .put(key, Bytes::from(data))
                .await
                .map_err(ApiError::internal)?;
            // the file may have been deleted or replaced meanwhile, its thumbnails with it:
            // this one would stay for good
            if !still_stored(core, collection_id, record_id, &original_key).await? {
                if let Err(err) = core.storage().delete(key).await {
                    tracing::warn!(key, error = %format!("{err:#}"), "failed to remove a file");
                }
                return Ok(Err("the file was not found".into()));
            }
            Ok(Ok(key.to_string()))
        }
        Err(err) => {
            // a corrupt or unsupported image: serve the original instead
            tracing::debug!(error = %format!("{err:#}"), "failed to create a thumbnail");
            Ok(Err(remember_not_thumbable(
                &original_key,
                "the image could not be decoded".into(),
            )))
        }
    }
}

/// `POST /api/files/token`: a short-lived token for protected files.
pub async fn token(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    auth: RequestAuth,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    // a file token acts with its record's role, not the key's: the guard refuses keys by the
    // path, and this keeps the refusal whatever path reaches the handler
    if auth.credential.api_key.is_some() {
        return Err(ApiError::forbidden("API keys can't make file tokens."));
    }
    let Some(record) = auth.any_record().cloned() else {
        return Err(ApiError::unauthorized("Missing auth context."));
    };
    let duration = record
        .collection
        .auth_options()
        .map(|a| a.file_token.duration)
        .unwrap_or(180);
    let token = record.issue(&core, TokenType::File, Map::new(), duration);

    let hook = &core.hooks.on_file_token_request;
    if !hook.has_handlers(Some(&record.collection)) {
        return Ok(Json(json!({ "token": token })).into_response());
    }
    let mut public = record.values.clone();
    for f in record.collection.fields.iter().filter(|f| f.is_secret()) {
        public.remove(&f.name);
    }
    let e = DataEvent {
        core: core.clone(),
        collection: Some(record.collection.clone()),
        request: Some(Arc::new(crate::records::api::request_info(
            &axum::http::Method::POST,
            &query,
            &headers,
            None,
            &auth,
            &core.registry(),
        ))),
        auth,
        data: crate::hooks::data([
            ("record", store::record_json(&record.collection, public)),
            ("token", token.into()),
        ]),
        response: None,
    };
    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let e = {
        let answered = answered.clone();
        hook.trigger(Some(&record.collection), e, move |e| async move {
            answered.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(e)
        })
        .await?
    };
    Ok(match e.response {
        Some(response) => response,
        None if answered.load(std::sync::atomic::Ordering::SeqCst) => {
            Json(json!({ "token": e.str("token") })).into_response()
        }
        None => StatusCode::OK.into_response(),
    })
}

/// The caller of a file download, from the `token` query parameter (file token) or the
/// `Authorization` header.
async fn client_auth(
    core: &Core,
    query: &HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Result<RequestAuth, ApiError> {
    if let Some(token) = query.get("token").filter(|t| !t.is_empty()) {
        return try_authenticate_as(core, token, TokenType::File).await;
    }
    match headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::token_from_header)
    {
        Some(token) => crate::auth::try_authenticate(core, token).await,
        None => Ok(RequestAuth::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_noted_files_stay_within_their_limit() {
        let file = ("s".to_string(), "k".to_string());
        // some were noted while the drained ones couldn't be recorded
        let mut noted = vec![file.clone()];
        note(&mut noted, vec![file; MAX_UNREMOVED]);
        assert_eq!(noted.len(), MAX_UNREMOVED);
    }

    /// The names of the stored files under `dir` (without the temporary ones).
    fn on_disk(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with(".tmp-"))
            .collect();
        names.sort();
        names
    }

    fn new_files(folder: &str, count: usize) -> Vec<NewFile> {
        (0..count)
            .map(|i| NewFile {
                storage: None,
                staged: None,
                key: format!("c/{folder}/f{i}.bin"),
                data: Bytes::from(vec![b'x'; 20_000]),
            })
            .collect()
    }

    fn names_of(written: &[NewFile]) -> Vec<String> {
        written
            .iter()
            .map(|f| f.key.rsplit('/').next().unwrap().to_string())
            .collect()
    }

    /// Polls `future` once a moment until `ready` says its operation reached the state the test
    /// waits for, then returns (the caller drops the future: it was stopped there). Fails if the
    /// future finishes first, or the state never comes.
    async fn stopped_when<F: std::future::Future>(
        future: F,
        what: &str,
        mut ready: impl FnMut() -> bool,
    ) {
        let mut future = Box::pin(future);
        for _ in 0..1000 {
            let done = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(future.as_mut().poll(cx).is_ready())
            })
            .await;
            assert!(!done, "finished before {what}");
            if ready() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting until {what}");
    }

    /// A save that is stopped while it stores its files (a timeout drops it) is stopped in a known
    /// place here: the second write of three is held before its rename, the first is stored.
    /// The files it stored and the one it was storing are tracked, the third was never started,
    /// and the held write goes on to end in its own task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_that_is_stopped_keeps_the_files_it_stored_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        // (the writes of a storage are numbered from 1, in the order they are started)
        let pause = crate::storage::Pause::new("stopped-write/f1.bin#2");
        let folder = dir.path().join("c").join("stopped-write");
        let mut plan = FilePlan {
            new: new_files("stopped-write", 3),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        stopped_when(
            write(&storage, &mut plan, &mut written),
            "the second write is held",
            || on_disk(&folder) == ["f0.bin"] && temporary_in(&folder) == 1,
        )
        .await;
        assert_eq!(names_of(&written), ["f0.bin", "f1.bin"]);
        assert_eq!(on_disk(&folder), ["f0.bin"]);
        // (the write that was stopped goes on)
        pause.gate.add_permits(1);
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin"]);
        assert_eq!(temporary_in(&folder), 0);
        // (everything that is stored is tracked, and a rollback removes it)
        discard_from(&storage, &mut written, 0).await;
        assert!(written.is_empty());
        assert_eq!(files_in(&folder), Vec::<String>::new());
    }

    /// Removing files, stopped in a known place: the second of three deletes (the files go from
    /// the last) is held at its start, once the first has finished. The one being deleted and
    /// the one before it stay tracked, the file of the first delete is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_that_is_stopped_keeps_the_files_it_did_not_delete_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let folder = dir.path().join("c").join("stopped-removal");
        let mut plan = FilePlan {
            new: new_files("stopped-removal", 3),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        write(&storage, &mut plan, &mut written).await.unwrap();
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin", "f2.bin"]);
        let pause = crate::storage::Pause::new("delete:c/stopped-removal/f1.bin");
        // (stopped when the second delete has arrived at its hold: the first has returned)
        stopped_when(
            discard_from(&storage, &mut written, 0),
            "the second delete is held",
            || pause.reached() == 1,
        )
        .await;
        assert_eq!(names_of(&written), ["f0.bin", "f1.bin"]);
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin"]);
        // (the held delete belonged to the future that was dropped: nothing more happens)
        drop(pause);
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin"]);
    }

    /// The files of a save are removed from the storage they were written to, also when the
    /// storage was replaced meanwhile (an S3 setting changed): the one that started the write
    /// knows about it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rollback_uses_the_storage_that_wrote_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let old = Arc::new(Storage::local(dir.path()));
        let replacement = Arc::new(Storage::local(dir.path()));
        let pause = crate::storage::Pause::new("replaced/f0.bin");
        let folder = dir.path().join("c").join("replaced");
        let mut plan = FilePlan {
            new: new_files("replaced", 1),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        stop_a_held_write(&old, &mut plan, &mut written, &folder).await;
        // the rollback is given the new storage, which knows of no write
        discard_from(&replacement, &mut written, 0).await;
        pause.gate.add_permits(1);
        assert!(old.writes_ended(std::time::Duration::from_secs(10)).await);
        let left = files_in(&folder);
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    /// The first file of a multipart body made of `data`.
    async fn multipart_of(data: &[u8]) -> Multipart {
        let mut body =
            b"--X\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a.bin\"\r\n\r\n"
                .to_vec();
        body.extend_from_slice(data);
        body.extend_from_slice(
            b"\r\n--X\r\nContent-Disposition: form-data; name=\"next\"\r\n\r\nvalue\r\n--X--\r\n",
        );
        let request = Request::builder()
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=X")
            .body(Body::from(body))
            .unwrap();
        Multipart::from_request(request, &()).await.unwrap()
    }

    /// Polls `condition` for a few seconds at most; a test that waits for something that never
    /// happens fails here instead of hanging.
    async fn until(what: &str, mut condition: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if condition() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting until {what}");
    }

    fn files_in(folder: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect()
    }

    fn temporary_in(folder: &std::path::Path) -> usize {
        files_in(folder)
            .iter()
            .filter(|n| n.starts_with(".tmp-"))
            .count()
    }

    /// Polls a `write` until its file is held, written to its temporary name, then drops it (a
    /// timeout stopped it); the write goes on in its own task.
    async fn stop_a_held_write(
        storage: &Arc<Storage>,
        plan: &mut FilePlan,
        written: &mut Vec<NewFile>,
        folder: &std::path::Path,
    ) {
        let mut future = Box::pin(write(storage, plan, written));
        for _ in 0..1000 {
            let _ = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(future.as_mut().poll(cx).is_ready())
            })
            .await;
            if temporary_in(folder) > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the write was never held before its rename");
    }

    /// Files stored before their write, marked so (see [`Staged`]).
    fn staged_files(folder: &str, count: usize, fresh_id: bool) -> Vec<NewFile> {
        let mut files = new_files(folder, count);
        for (i, file) in files.iter_mut().enumerate() {
            file.staged = Some(Staged {
                failed: None,
                record_id: folder.into(),
                name: format!("f{i}.bin"),
                fresh_id,
            });
        }
        files
    }

    /// Files stored before their write are left as they are by it, except one that a removal of
    /// the record's files took before the write held the record's lock (its record id wasn't
    /// made for the write): that one is stored again. None is tracked twice.
    #[tokio::test]
    async fn a_write_stores_again_a_staged_file_that_was_removed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let folder = dir.path().join("c").join("staged-gone");
        let staged = store_staged(
            &storage,
            FilePlan {
                new: staged_files("staged-gone", 2, false),
                removed: Vec::new(),
            },
        )
        .await
        .unwrap()
        .hand_over();
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin"]);
        // (removed as by a removal of the deleted record's files)
        storage.delete("c/staged-gone/f1.bin").await.unwrap();
        let mut plan = FilePlan {
            new: staged_files("staged-gone", 2, false),
            removed: Vec::new(),
        };
        let mut written = staged;
        write(&storage, &mut plan, &mut written).await.unwrap();
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin"]);
        assert_eq!(names_of(&written), ["f0.bin", "f1.bin"]);
    }

    /// A record id made for its write is known to nothing else: its staged files aren't looked
    /// for again.
    #[tokio::test]
    async fn a_write_trusts_the_staged_files_of_a_fresh_id() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let folder = dir.path().join("c").join("staged-fresh");
        let mut plan = FilePlan {
            new: staged_files("staged-fresh", 1, true),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        write(&storage, &mut plan, &mut written).await.unwrap();
        assert!(on_disk(&folder).is_empty());
        assert!(written.is_empty());
    }

    /// Files stored before their write that are dropped before the write tracks them (the client
    /// went away during the upload) are removed, the one being stored too once it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn staged_files_that_are_dropped_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let folder = dir.path().join("c").join("staged-dropped");
        let pause = crate::storage::Pause::new("staged-dropped/f1.bin");
        let plan = FilePlan {
            new: staged_files("staged-dropped", 2, true),
            removed: Vec::new(),
        };
        stopped_when(
            store_staged(&storage, plan),
            "the second file is held",
            || on_disk(&folder) == ["f0.bin"] && temporary_in(&folder) == 1,
        )
        .await;
        pause.gate.add_permits(1);
        // (removed in a task of its own, once the held write has ended)
        for _ in 0..1000 {
            if files_in(&folder).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        assert_eq!(files_in(&folder), Vec::<String>::new());
    }

    /// Staged files that are handed over are kept.
    #[tokio::test]
    async fn staged_files_that_are_handed_over_stay() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let folder = dir.path().join("c").join("staged-kept");
        let plan = FilePlan {
            new: staged_files("staged-kept", 3, true),
            removed: Vec::new(),
        };
        let files = store_staged(&storage, plan).await.unwrap().hand_over();
        assert_eq!(names_of(&files), ["f0.bin", "f1.bin", "f2.bin"]);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(on_disk(&folder), ["f0.bin", "f1.bin", "f2.bin"]);
    }

    /// A write that was stopped and is still under way when the files are removed is waited for:
    /// it doesn't store its file after they were deleted, nor leave a temporary one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_waits_for_a_stopped_write_that_is_still_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let pause = crate::storage::Pause::new("paused-write");
        let folder = dir.path().join("c").join("paused-write");
        let mut plan = FilePlan {
            new: new_files("paused-write", 1),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        stop_a_held_write(&storage, &mut plan, &mut written, &folder).await;
        // (the write goes on, and is let through while the removal waits for it)
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            pause.gate.add_permits(1);
        };
        tokio::join!(discard_from(&storage, &mut written, 0), release);
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        let left = files_in(&folder);
        assert!(left.is_empty(), "left behind: {left:?}");
        assert!(written.is_empty());
    }

    /// A write that outlives the removal's wait doesn't publish: it removes its temporary file and
    /// never renames, so the file never appears (not even for a moment) after the removal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_that_outlives_the_wait_of_a_removal_never_publishes_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        let pause = crate::storage::Pause::new("paused-late");
        let folder = dir.path().join("c").join("paused-late");
        let mut plan = FilePlan {
            new: new_files("paused-late", 1),
            removed: Vec::new(),
        };
        let mut written = Vec::new();
        stop_a_held_write(&storage, &mut plan, &mut written, &folder).await;
        // the removal gives up waiting (a short wait in tests), and the write ends after it
        discard_from(&storage, &mut written, 0).await;
        pause.gate.add_permits(1);
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        let left = files_in(&folder);
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    /// Two writes of one key under way: the first to end doesn't make a removal stop waiting
    /// for the other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_waits_for_every_write_of_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));
        // (a wait far past what the checks below take, however slow the machine: "still
        // pending" is looked at well before it ends)
        storage.set_write_wait(std::time::Duration::from_secs(60));
        // (the writes of the key are numbered from 1, in the order they are started)
        let first = crate::storage::Pause::new("paused-twice/f.bin#1");
        let second = crate::storage::Pause::new("paused-twice/f.bin#2");
        let folder = dir.path().join("c").join("paused-twice");
        let key = "c/paused-twice/f.bin";
        let mut writes = Vec::new();
        for held in 1..=2 {
            let storage = storage.clone();
            writes.push(tokio::spawn(async move {
                storage.put(key, Bytes::from_static(b"x")).await
            }));
            until("a write is held", || temporary_in(&folder) == held).await;
        }
        // the removal starts while both are held: its first poll takes its snapshot of the writes
        let mut removal = Box::pin(storage.delete(key));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut removal)
                .await
                .is_err(),
            "the removal ended with two writes held"
        );
        // the first one ends: the removal still waits for the second
        first.gate.add_permits(1);
        until("one write has ended", || temporary_in(&folder) == 1).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut removal)
                .await
                .is_err(),
            "the removal didn't wait for the second write"
        );
        second.gate.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(10), removal)
            .await
            .expect("the removal never ended")
            .unwrap();
        for write in writes {
            write.await.unwrap().unwrap();
        }
        assert_eq!(files_in(&folder), Vec::<String>::new());
    }

    /// A removal has one wait for all the writes of its key, not one for each: with writes that
    /// never end it is over after one wait, and each of them removes its own file when it ends.
    /// The wait is measured against the removal's own wait for a single held write (the same
    /// deadline, whatever the speed of the machine): three waits one after the other would take
    /// about three times as long.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_has_one_deadline_for_all_its_writes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::local(dir.path()));

        // one held write: how long a removal waits
        let single = crate::storage::Pause::new("deadline-single/");
        let folder = dir.path().join("c").join("deadline-single");
        let key = "c/deadline-single/f.bin";
        let write = {
            let storage = storage.clone();
            tokio::spawn(async move { storage.put(key, Bytes::from_static(b"x")).await })
        };
        until("the write is held", || temporary_in(&folder) == 1).await;
        let started = std::time::Instant::now();
        storage.delete(key).await.unwrap();
        let one_wait = started.elapsed();
        single.gate.add_permits(1);
        write.await.unwrap().unwrap();

        // three held writes of one key
        let triple = crate::storage::Pause::new("deadline-triple/");
        let folder = dir.path().join("c").join("deadline-triple");
        let key = "c/deadline-triple/f.bin";
        let writes: Vec<_> = (0..3)
            .map(|_| {
                let storage = storage.clone();
                tokio::spawn(async move { storage.put(key, Bytes::from_static(b"x")).await })
            })
            .collect();
        until("all writes are held", || temporary_in(&folder) == 3).await;
        let started = std::time::Instant::now();
        storage.delete(key).await.unwrap();
        let three_writes = started.elapsed();
        assert!(
            three_writes < one_wait * 2,
            "the removal waited {three_writes:?} for three writes, {one_wait:?} for one"
        );
        triple.gate.add_permits(3);
        assert!(
            storage
                .writes_ended(std::time::Duration::from_secs(10))
                .await
        );
        for write in writes {
            write.await.unwrap().unwrap();
        }
        assert_eq!(files_in(&folder), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_file_past_its_cap_is_cut_as_it_is_read() {
        let data: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
        // without a cap: all of it
        let mut multipart = multipart_of(&data).await;
        let mut field = multipart.next_field().await.unwrap().unwrap();
        assert_eq!(read_file(&mut field, None).await.unwrap().len(), data.len());
        // a cap below the size: one byte past the cap is kept (enough to fail the field's check)
        // and the rest is read and dropped, so the next field is still read
        let mut multipart = multipart_of(&data).await;
        let mut field = multipart.next_field().await.unwrap().unwrap();
        let held = read_file(&mut field, Some(1000)).await.unwrap();
        assert_eq!(held.len(), 1001);
        assert_eq!(&held[..], &data[..1001]);
        drop(field);
        let next = multipart.next_field().await.unwrap().unwrap();
        assert_eq!(next.name(), Some("next"));
        // a cap above the size: all of it
        let mut multipart = multipart_of(&data).await;
        let mut field = multipart.next_field().await.unwrap().unwrap();
        let held = read_file(&mut field, Some(10_000_000)).await.unwrap();
        assert_eq!(held.len(), data.len());
    }

    #[tokio::test]
    async fn the_upload_budget_follows_a_larger_limit() {
        let budget = Budget::new();
        let mb = ((1 << 20) / BUDGET_UNIT) as u32;
        assert_eq!(budget.for_limit(1).1, 512 * mb);
        assert_eq!(budget.for_limit(128).1, 1024 * mb);
        // and a lower limit later doesn't take the room back
        assert_eq!(budget.for_limit(1).1, 1024 * mb);
    }

    #[tokio::test]
    async fn uploads_in_memory_share_a_budget() {
        const MB: usize = 1 << 20;
        let budget = Budget::new();
        let grow = async |share: &UploadShare, bytes| share.0.lock().await.grow(bytes).await;
        let waits = async |share: &UploadShare, bytes| {
            tokio::time::timeout(std::time::Duration::from_millis(100), grow(share, bytes))
                .await
                .is_err()
        };
        let first = budget.share(1);
        let second = budget.share(1);
        let third = budget.share(1);
        grow(&first, 400 * MB).await.unwrap();
        grow(&second, 100 * MB).await.unwrap();
        // past the budget's 512 MB, one request goes on
        grow(&second, 100 * MB).await.unwrap();
        // and the next one waits, for it or for room
        assert!(waits(&third, 100 * MB).await);
        drop(second);
        grow(&third, 0).await.unwrap();
        grow(&third, 1).await.unwrap();
    }

    #[test]
    fn ranges() {
        use ByteRange::*;
        assert_eq!(parse_range("bytes=0-99"), Some(From(0, Some(99))));
        assert_eq!(parse_range("bytes=100-"), Some(From(100, None)));
        assert_eq!(parse_range("bytes=-5"), Some(Last(5)));
        for bad in [
            "bytes=5-1",
            "bytes=a-b",
            "bytes=0-1,4-5",
            "bytes=",
            "bytes=-",
            "items=0-1",
            "bytes=+1-2",
        ] {
            assert_eq!(parse_range(bad), None, "{bad}");
        }
        assert_eq!(From(0, Some(99)).resolve(50), Some((0, 49)));
        assert_eq!(From(50, None).resolve(50), None);
        assert_eq!(Last(10).resolve(5), Some((0, 4)));
        assert_eq!(Last(0).resolve(5), None);
        assert_eq!(From(0, None).resolve(0), None);
    }

    #[test]
    fn names() {
        let n = normalize_name("My Holiday Photo.JPG", b"");
        assert!(n.starts_with("my_holiday_photo_"), "{n}");
        assert!(n.ends_with(".jpg"), "{n}");
        assert!(valid_name(&n));

        let n = normalize_name("../../etc/passwd", b"");
        assert!(n.starts_with("passwd_") && valid_name(&n), "{n}");
        let n = normalize_name(".htaccess", b"");
        assert!(valid_name(&n), "{n}");
        let n = normalize_name("a.b", b"");
        assert!(
            n.len() > 10 && n.ends_with(".b"),
            "short names get a random part: {n}"
        );
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        assert!(normalize_name("noext", png).ends_with(".png"));
        assert!(normalize_name("camelCaseName.txt", b"").starts_with("camel_case_name_"));
        // capitals in a row are one word, as in PocketBase
        for (original, stored) in [
            ("IMG_2024-01-02.png", "img_2024_01_02_"),
            ("DSC00123.JPG", "dsc00123_"),
            ("myPhotoABC.txt", "my_photo_abc_"),
            ("HTMLParser.txt", "htmlparser_"),
            ("a1B2C.txt", "a1_b2_c_"),
        ] {
            let name = normalize_name(original, b"");
            assert!(name.starts_with(stored), "{original}: {name}");
        }
    }

    #[test]
    fn mime_detection() {
        assert_eq!(
            detect_mime(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", "x.txt"),
            "image/png",
            "content wins"
        );
        assert_eq!(detect_mime(b"hello", "notes.txt"), "text/plain");
        assert_eq!(
            detect_mime(b"<svg></svg>", "x.txt"),
            "image/svg+xml",
            "svg by content"
        );
        assert_eq!(
            detect_mime(b"not an image", "fake.png"),
            "text/plain",
            "names don't decide"
        );
        assert_eq!(detect_mime(b"<h1>x</h1>", "page.html"), "text/html");
        assert_eq!(
            detect_mime(&[0xff, 0xfe, 0x00, 0x01], "x.png"),
            "application/octet-stream"
        );
    }

    #[test]
    fn thumb_sizes() {
        assert_eq!(
            ThumbSize::parse("100x50"),
            Some(ThumbSize {
                width: 100,
                height: 50,
                crop: Crop::Center
            })
        );
        assert_eq!(ThumbSize::parse("100x50t").unwrap().crop, Crop::Top);
        assert_eq!(ThumbSize::parse("0x300").unwrap().width, 0);
        for bad in [
            "", "x", "100", "0x0", "0x100f", "axb", "100x100z", "99999x1",
        ] {
            assert!(ThumbSize::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn thumbnails() {
        let mut img = image::RgbImage::new(400, 200);
        for (x, _, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 255) as u8, 10, 20]);
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();

        for (raw, expected) in [
            ("100x100", (100, 100)),
            ("100x100t", (100, 100)),
            ("100x100f", (100, 50)),
            ("0x50", (100, 50)),
            ("200x0", (200, 100)),
        ] {
            let out = make_thumb(&png, ThumbSize::parse(raw).unwrap()).unwrap();
            let decoded = image::load_from_memory(&out).unwrap();
            assert_eq!((decoded.width(), decoded.height()), expected, "{raw}");
        }
        assert!(make_thumb(b"not an image", ThumbSize::parse("10x10").unwrap()).is_err());
    }

    /// A picture with a red box at its left (a landscape one), as bytes in `format`.
    fn picture(width: u32, height: u32, format: image::ImageFormat, alpha: bool) -> Vec<u8> {
        let mut img = image::RgbaImage::from_pixel(width, height, image::Rgba([20, 120, 220, 255]));
        for y in 0..height / 4 {
            for x in 0..width / 4 {
                img.put_pixel(
                    x,
                    y,
                    image::Rgba([255, 0, 0, if alpha { 128 } else { 255 }]),
                );
            }
        }
        let img = if alpha {
            DynamicImage::ImageRgba8(img)
        } else {
            DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(img).to_rgb8())
        };
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    /// `jpeg` with an EXIF orientation (1 to 8) after its start.
    fn with_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08".to_vec();
        exif.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1]);
        exif.extend_from_slice(&orientation.to_be_bytes());
        exif.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xff, 0xe1]);
        out.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn red_at(img: &DynamicImage) -> (f64, f64) {
        let rgb = img.to_rgb8();
        let (mut xs, mut ys, mut n) = (0.0, 0.0, 0.0);
        for (x, y, p) in rgb.enumerate_pixels() {
            if p[0] > 200 && p[1] < 80 && p[2] < 80 {
                xs += x as f64;
                ys += y as f64;
                n += 1.0;
            }
        }
        assert!(n > 0.0, "no red in the thumbnail");
        (xs / n / rgb.width() as f64, ys / n / rgb.height() as f64)
    }

    #[test]
    fn a_fitted_thumbnail_is_never_larger_than_the_picture() {
        let size_of = |raw: &str, data: &[u8]| {
            let out = make_thumb(data, ThumbSize::parse(raw).unwrap()).unwrap();
            let thumb = image::load_from_memory(&out).unwrap();
            (thumb.width(), thumb.height())
        };
        let small = picture(30, 20, image::ImageFormat::Png, false);
        assert_eq!(size_of("300x300f", &small), (30, 20));
        assert_eq!(size_of("300x100f", &small), (30, 20));
        assert_eq!(size_of("20x20f", &small), (20, 13));
        // the other sizes enlarge, as in PocketBase
        assert_eq!(size_of("60x60", &small), (60, 60));
        assert_eq!(size_of("60x0", &small), (60, 40));
        // measured as the picture is shown, not as it is stored
        let jpeg = picture(30, 20, image::ImageFormat::Jpeg, false);
        assert_eq!(size_of("20x30f", &with_orientation(&jpeg, 6)), (20, 30));
    }

    #[test]
    fn a_photo_is_turned_as_its_metadata_says() {
        let jpeg = picture(400, 200, image::ImageFormat::Jpeg, false);
        let fit = ThumbSize::parse("100x100f").unwrap();
        // not turned: landscape, the red box at the left and top
        let plain = image::load_from_memory(&make_thumb(&jpeg, fit).unwrap()).unwrap();
        assert_eq!((plain.width(), plain.height()), (100, 50));
        let (x, y) = red_at(&plain);
        assert!(x < 0.2 && y < 0.2, "{x} {y}");
        // turned 90 degrees clockwise (what a phone held upright writes): portrait, the box at the
        // top right
        let turned =
            image::load_from_memory(&make_thumb(&with_orientation(&jpeg, 6), fit).unwrap())
                .unwrap();
        assert_eq!((turned.width(), turned.height()), (50, 100));
        let (x, y) = red_at(&turned);
        assert!(x > 0.8 && y < 0.2, "{x} {y}");
        // the box that is cropped to is the turned picture's, not the stored one's
        let square = ThumbSize::parse("100x100").unwrap();
        let cropped =
            image::load_from_memory(&make_thumb(&with_orientation(&jpeg, 6), square).unwrap())
                .unwrap();
        assert_eq!((cropped.width(), cropped.height()), (100, 100));
        // the other turns and flips give a portrait or a landscape as they should
        for (orientation, portrait) in [
            (1, false),
            (2, false),
            (3, false),
            (5, true),
            (6, true),
            (7, true),
            (8, true),
        ] {
            let out = image::load_from_memory(
                &make_thumb(&with_orientation(&jpeg, orientation), fit).unwrap(),
            )
            .unwrap();
            assert_eq!(
                out.height() > out.width(),
                portrait,
                "orientation {orientation}"
            );
        }
    }

    #[test]
    fn a_thumbnail_is_saved_as_a_small_file_of_the_kind_of_its_picture() {
        let magic = |bytes: &[u8]| match bytes {
            [0xff, 0xd8, ..] => "jpeg",
            [0x89, b'P', b'N', b'G', ..] => "png",
            [b'G', b'I', b'F', ..] => "gif",
            _ => "other",
        };
        let size = ThumbSize::parse("100x100").unwrap();
        for (source, alpha, expected) in [
            (image::ImageFormat::Jpeg, false, "jpeg"),
            (image::ImageFormat::Png, false, "png"),
            (image::ImageFormat::Png, true, "png"),
            (image::ImageFormat::Gif, false, "gif"),
            // a WebP photograph is a JPEG, a WebP with transparency a PNG
            (image::ImageFormat::WebP, false, "jpeg"),
            (image::ImageFormat::WebP, true, "png"),
        ] {
            let out = make_thumb(&picture(300, 200, source, alpha), size).unwrap();
            assert_eq!(magic(&out), expected, "{source:?} alpha {alpha}");
            assert_eq!(
                image::load_from_memory(&out).unwrap().width(),
                100,
                "{source:?}"
            );
        }
    }

    #[test]
    fn a_large_picture_is_reduced_before_it_is_resized_with_the_same_result_size() {
        let png = picture(2400, 1600, image::ImageFormat::Png, false);
        for (raw, expected) in [
            ("100x100", (100, 100)),
            ("100x100b", (100, 100)),
            ("300x200f", (300, 200)),
            ("0x120", (180, 120)),
            ("90x0", (90, 60)),
            // as large as the picture or larger: not reduced first
            ("2400x1600f", (2400, 1600)),
            ("3000x2000", (3000, 2000)),
        ] {
            let out = make_thumb(&png, ThumbSize::parse(raw).unwrap()).unwrap();
            let decoded = image::load_from_memory(&out).unwrap();
            assert_eq!((decoded.width(), decoded.height()), expected, "{raw}");
        }
        // the red box (a quarter of each side) is where it was
        let out = make_thumb(&png, ThumbSize::parse("120x80f").unwrap()).unwrap();
        let (x, y) = red_at(&image::load_from_memory(&out).unwrap());
        assert!(
            (x - 0.125).abs() < 0.03 && (y - 0.125).abs() < 0.03,
            "{x} {y}"
        );
    }
}
