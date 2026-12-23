//! Bulk import: CSV or NDJSON loaded into a collection with `COPY`.
//!
//! The input is read as it arrives. Each row is checked as a new record is (types, limits,
//! required fields, relations), then rows are copied a chunk at a time in one transaction.
//! What only the database can refuse (a unique index, a constraint) fails a whole `COPY`, so
//! such a chunk is split until the rows at fault are alone; the others are loaded.
//! Request hooks and API rules don't run: this is for superusers.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, header};
use bytes::Bytes;
use chrono::Utc;
use futures_util::{SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_postgres::Transaction;

use super::values::{self, Values};
use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::{Collection, Field, FieldKind, Storage};
use crate::collections::schema::table_ref;
use crate::collections::store::Registry;
use crate::core::Core;
use crate::error::ApiError;
use crate::filter::quote_ident;
use crate::validation::Errors;

/// Rows copied at once.
const CHUNK: usize = 1000;
/// The most one row may be, in bytes.
const MAX_ROW: usize = 8 << 20;
/// The most rows whose errors are reported (all are counted).
const MAX_REPORTED: usize = 1000;
/// Keys an exported record has that aren't fields.
const IGNORED: [&str; 3] = ["collectionId", "collectionName", "expand"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A header naming the fields, then a record per row (RFC 4180).
    Csv,
    /// A JSON object per line.
    Ndjson,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub format: Format,
    /// Load nothing if any row fails.
    pub atomic: bool,
    /// Publish a realtime event for each record.
    pub realtime: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub imported: u64,
    pub failed: u64,
    /// The first `MAX_REPORTED` failed rows, in the order of the input.
    pub errors: Vec<RowError>,
    /// The errors while importing, by row (rows fail in different passes, not in order).
    #[serde(skip)]
    failures: BTreeMap<u64, Map<String, Value>>,
}

#[derive(Debug, Serialize)]
pub struct RowError {
    /// 1 for the first record (a CSV header isn't counted, nor are blank lines).
    pub row: u64,
    /// As a failed record request's `data`.
    pub data: Map<String, Value>,
}

impl Report {
    fn fail(&mut self, row: u64, data: Map<String, Value>) {
        self.failed += 1;
        self.failures.insert(row, data);
        if self.failures.len() > MAX_REPORTED {
            self.failures.pop_last();
        }
    }

    fn finish(&mut self) {
        self.errors = std::mem::take(&mut self.failures)
            .into_iter()
            .map(|(row, data)| RowError { row, data })
            .collect();
    }
}

/// An error that isn't about one field.
fn row_error(code: &'static str, message: impl Into<String>) -> Map<String, Value> {
    let mut errors = Errors::new();
    errors.add("row", code, message);
    errors.to_json()
}

/// A record read from the input: its fields as given, or why it couldn't be read.
type Parsed = Result<Map<String, Value>, String>;

/// Why a row too large to be read fails.
const TOO_LARGE: &str = "The row is larger than 8 MB.";

/// Splits the input into records as it arrives.
enum Reader {
    Csv(Box<Csv>),
    Ndjson {
        rest: Vec<u8>,
        /// In a line too large to be read, until its end.
        skipping: bool,
    },
}

struct Csv {
    reader: csv_core::Reader,
    record: Vec<u8>,
    ends: Vec<usize>,
    written: usize,
    fields: usize,
    header: Option<Vec<String>>,
    /// Why the record being read fails, once it is too large: the rest of it is skipped.
    skipping: Option<&'static str>,
}

impl Csv {
    /// Reads what `input` completes; an empty `input` is the end.
    fn push(
        &mut self,
        c: &Collection,
        mut input: &[u8],
        out: &mut Vec<Parsed>,
    ) -> Result<(), String> {
        use csv_core::ReadRecordResult as Read;
        let end = input.is_empty();
        loop {
            let (result, read, wrote, ended) = self.reader.read_record(
                input,
                &mut self.record[self.written..],
                &mut self.ends[self.fields..],
            );
            input = &input[read..];
            self.written += wrote;
            self.fields += ended;
            match result {
                Read::InputEmpty if end => {}
                Read::InputEmpty => return Ok(()),
                Read::OutputFull if self.record.len() < MAX_ROW => {
                    self.record.resize(self.record.len() * 2, 0);
                }
                Read::OutputEndsFull
                    if self.ends.len() < crate::collections::validate::MAX_FIELDS * 2 =>
                {
                    self.ends.resize(self.ends.len() * 2, 0);
                }
                Read::OutputFull | Read::OutputEndsFull => {
                    let (why, header) = if result == Read::OutputFull {
                        (TOO_LARGE, "The header is larger than 8 MB.")
                    } else {
                        (
                            "The row has too many columns.",
                            "The header has too many columns.",
                        )
                    };
                    if self.header.is_none() {
                        return Err(header.into());
                    }
                    // (what is read of it is thrown away)
                    self.skipping.get_or_insert(why);
                    (self.written, self.fields) = (0, 0);
                }
                Read::Record => {
                    if let Some(why) = self.skipping.take() {
                        (self.written, self.fields) = (0, 0);
                        out.push(Err(why.into()));
                        continue;
                    }
                    let row = self.take(c)?;
                    out.extend(row);
                }
                Read::End => return Ok(()),
            }
        }
    }

    /// The record just read: the header is kept, anything else is a row.
    fn take(&mut self, c: &Collection) -> Result<Option<Parsed>, String> {
        let mut start = 0;
        let cells: Vec<Result<&str, _>> = self.ends[..self.fields]
            .iter()
            .map(|&end| {
                let cell = std::str::from_utf8(&self.record[start..end]);
                start = end;
                cell
            })
            .collect();
        (self.written, self.fields) = (0, 0);
        let Some(header) = &self.header else {
            let header: Vec<String> = cells
                .into_iter()
                .map(|cell| {
                    cell.map(|name| name.trim_start_matches('\u{feff}').trim().to_string())
                        .map_err(|_| "The header isn't UTF-8.".to_string())
                })
                .collect::<Result<_, _>>()?;
            check_columns(c, &header)?;
            self.header = Some(header);
            return Ok(None);
        };
        if cells.len() != header.len() {
            return Ok(Some(Err(format!(
                "The row has {} columns and the header {}.",
                cells.len(),
                header.len()
            ))));
        }
        let mut record = Map::with_capacity(header.len());
        for (name, cell) in header.iter().zip(cells) {
            let Ok(cell) = cell else {
                return Ok(Some(Err("The row isn't UTF-8.".into())));
            };
            record.insert(name.clone(), cell_value(c.field(name), cell));
        }
        Ok(Some(Ok(record)))
    }
}

/// A header must name fields, each once: a misspelled column would otherwise be data lost.
fn check_columns(c: &Collection, header: &[String]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for name in header {
        if c.field(name).is_none() && !IGNORED.contains(&name.as_str()) {
            return Err(format!("There is no field {name:?}."));
        }
        if !seen.insert(name) {
            return Err(format!("The column {name:?} appears twice."));
        }
    }
    Ok(())
}

/// What a CSV cell means for the field: lists, JSON and points are written as JSON.
fn cell_value(field: Option<&Field>, cell: &str) -> Value {
    let text = || Value::String(cell.to_string());
    let Some(field) = field else {
        return text();
    };
    match field.storage() {
        Storage::Multi if cell.is_empty() => Value::Array(Vec::new()),
        Storage::Multi if cell.starts_with('[') => {
            serde_json::from_str(cell).unwrap_or_else(|_| text())
        }
        Storage::Json if cell.is_empty() => Value::Null,
        // (a cell that isn't JSON is that text)
        Storage::Json => serde_json::from_str(cell).unwrap_or_else(|_| text()),
        _ => text(),
    }
}

impl Reader {
    fn new(format: Format) -> Self {
        match format {
            Format::Csv => Reader::Csv(Box::new(Csv {
                reader: csv_core::Reader::new(),
                record: vec![0; 4096],
                ends: vec![0; 64],
                written: 0,
                fields: 0,
                header: None,
                skipping: None,
            })),
            Format::Ndjson => Reader::Ndjson {
                rest: Vec::new(),
                skipping: false,
            },
        }
    }

    /// The records `input` completes; an empty `input` is the end. An error (a CSV header that
    /// can't be read) stops the import.
    fn push(&mut self, c: &Collection, mut input: &[u8]) -> Result<Vec<Parsed>, String> {
        let mut out = Vec::new();
        match self {
            Reader::Csv(csv) => csv.push(c, input, &mut out)?,
            Reader::Ndjson { rest, skipping } => {
                let end = input.is_empty();
                if *skipping {
                    match input.iter().position(|&b| b == b'\n') {
                        Some(i) => input = &input[i + 1..],
                        None if end => {}
                        None => return Ok(out),
                    }
                    *skipping = false;
                    out.push(Err(TOO_LARGE.into()));
                }
                rest.extend_from_slice(input);
                if end {
                    rest.push(b'\n');
                }
                let complete = rest.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                for line in rest[..complete].split(|&b| b == b'\n') {
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    if line.len() > MAX_ROW {
                        out.push(Err(TOO_LARGE.into()));
                        continue;
                    }
                    out.push(
                        serde_json::from_slice::<Map<String, Value>>(line)
                            .map_err(|_| "The line isn't a JSON object.".to_string()),
                    );
                }
                rest.drain(..complete);
                if rest.len() > MAX_ROW {
                    rest.clear();
                    *skipping = true;
                }
            }
        }
        Ok(out)
    }
}

/// A checked record on its way in.
struct Row {
    number: u64,
    values: Values,
}

/// The record a row asks for, checked as a new record is.
fn record(c: &Collection, body: &Map<String, Value>) -> Result<Values, Errors> {
    let mut errors = Errors::new();
    for (name, value) in body {
        if c.time_series.is_some() && name == "id" && super::api::chooses_id(value) {
            errors.invalid(
                name,
                "The ids of a time series are generated: leave it out.",
            );
        }
        match c.field(name) {
            Some(field) if matches!(field.kind, FieldKind::File(_)) => {
                let empty = matches!(value, Value::Null)
                    || value.as_str().is_some_and(str::is_empty)
                    || value.as_array().is_some_and(Vec::is_empty);
                if !empty {
                    errors.invalid(name, "Files can't be imported.");
                }
            }
            Some(_) => {}
            None if IGNORED.contains(&name.as_str()) => {}
            None => errors.invalid(name, "There is no such field."),
        }
    }
    let mut values: Values = c
        .fields
        .iter()
        .map(|f| (f.name.clone(), values::default_value(f)))
        .collect();
    let changes = values::apply_body(c, &mut values, body, true, &mut errors);
    values::finalize(c, &mut values, true, &Utc::now(), &mut errors);
    // the dates a migration brings stay as they were
    for field in &c.fields {
        if let FieldKind::Autodate(_) = field.kind
            && let Some(given) = body.get(&field.name)
            && !(given.is_null() || given.as_str().is_some_and(str::is_empty))
        {
            match values::normalize(field, given) {
                Ok(date) => {
                    values.insert(field.name.clone(), date);
                }
                Err(message) => errors.invalid(&field.name, message),
            }
        }
    }
    values::validate(c, &values, &changes, true, &mut errors);
    if errors.is_empty() {
        Ok(values)
    } else {
        Err(errors)
    }
}

/// Drops the rows whose relations point at records that don't exist, in one query per field.
/// A record may also name one of the rows before it, if that row is kept: the rows are copied
/// in their order, so it is in the database by then.
async fn check_relations(
    tx: &Transaction<'_>,
    registry: &Registry,
    c: &Collection,
    rows: &mut Vec<Row>,
    report: &mut Report,
) -> Result<(), ApiError> {
    let ids_of = |row: &Row, field: &Field| {
        values::as_strings(row.values.get(&field.name).unwrap_or(&Value::Null))
            .into_iter()
            .filter(|id| !id.is_empty())
            .collect::<Vec<_>>()
    };
    // each relation field with the ids it names that exist, and whether it is to `c`
    let mut relations = Vec::new();
    for field in &c.fields {
        let FieldKind::Relation(options) = &field.kind else {
            continue;
        };
        let wanted: Vec<String> = rows.iter().flat_map(|row| ids_of(row, field)).collect();
        if wanted.is_empty() {
            continue;
        }
        let target = match registry.by_id(&options.collection_id) {
            Some(target) => target,
            None => {
                return Err(ApiError::bad_request(format!(
                    "The relation {:?} points at no collection.",
                    field.name
                )));
            }
        };
        // (locked until the import commits, so that none is deleted meanwhile)
        let found: HashSet<String> = tx
            .query(
                &format!(
                    "SELECT id FROM {} WHERE id = ANY($1::text[]){}",
                    table_ref(&target.name),
                    crate::records::api::lock_of_targets(target)
                ),
                &[&wanted],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        relations.push((field, options.collection_id == c.id, found));
    }
    if relations.is_empty() {
        return Ok(());
    }
    let mut kept: HashSet<String> = HashSet::new();
    // (`retain` visits the rows in order)
    rows.retain(|row| {
        let missing = relations.iter().find(|(field, to_itself, found)| {
            ids_of(row, field)
                .iter()
                .any(|id| !found.contains(id) && !(*to_itself && kept.contains(id)))
        });
        if let Some((field, ..)) = missing {
            let mut errors = Errors::new();
            errors.add(
                &field.name,
                "validation_missing_rel_records",
                "Failed to find all relation records with the provided ids.",
            );
            report.fail(row.number, errors.to_json());
            return false;
        }
        if let Some(id) = row.values.get("id").and_then(Value::as_str) {
            kept.insert(id.to_string());
        }
        true
    });
    Ok(())
}

/// Appends a value as `COPY`'s text format writes it.
fn push_copy_text(out: &mut String, value: Option<String>) {
    let Some(value) = value else {
        out.push_str("\\N");
        return;
    };
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

async fn copy(
    tx: &Transaction<'_>,
    c: &Collection,
    rows: &[Row],
) -> Result<u64, tokio_postgres::Error> {
    let fields: Vec<&Field> = c.fields.iter().filter(|f| !f.is_generated()).collect();
    let columns: Vec<String> = fields.iter().map(|f| quote_ident(&f.name)).collect();
    let mut text = String::new();
    for row in rows {
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                text.push('\t');
            }
            let value = row.values.get(&field.name).unwrap_or(&Value::Null);
            push_copy_text(&mut text, values::to_param(field, value));
        }
        text.push('\n');
    }
    let sql = format!(
        "COPY {} ({}) FROM STDIN",
        table_ref(&c.name),
        columns.join(", ")
    );
    let sink = tx.copy_in::<_, Bytes>(&sql).await?;
    futures_util::pin_mut!(sink);
    sink.send(Bytes::from(text)).await?;
    sink.finish().await
}

/// Copies the rows, halving a chunk the database refuses until the rows it refuses are alone.
async fn load(
    tx: &Transaction<'_>,
    registry: &Registry,
    c: &Collection,
    mut rows: Vec<Row>,
    report: &mut Report,
) -> Result<(), ApiError> {
    if rows.is_empty() {
        return Ok(());
    }
    tx.batch_execute("SAVEPOINT bulk").await?;
    let err = match copy(tx, c, &rows).await {
        Ok(n) => {
            report.imported += n;
            return tx
                .batch_execute("RELEASE SAVEPOINT bulk")
                .await
                .map_err(ApiError::from);
        }
        Err(err) => err,
    };
    tx.batch_execute("ROLLBACK TO SAVEPOINT bulk; RELEASE SAVEPOINT bulk")
        .await?;
    // only what is about the data is a row's fault
    let data = err
        .as_db_error()
        .filter(|db| crate::db::is_data_error(db))
        .map(|db| db.message().to_string());
    let Some(message) = data else {
        return Err(ApiError::from(err));
    };
    if let [row] = rows.as_slice() {
        let error = super::api::write_error(err, c, "Failed to import the record.");
        let data = if error.data.is_empty() {
            row_error("validation_invalid", message)
        } else {
            error.data
        };
        report.fail(row.number, data);
        return Ok(());
    }
    let mut second = rows.split_off(rows.len() / 2);
    Box::pin(load(tx, registry, c, rows, report)).await?;
    // (a row of the second half may name one of the first that was refused)
    check_relations(tx, registry, c, &mut second, report).await?;
    Box::pin(load(tx, registry, c, second, report)).await
}

/// Refuses what can't be imported into.
fn check_target(c: &Collection) -> Result<(), ApiError> {
    if c.is_view() {
        return Err(ApiError::bad_request("View collections are read-only."));
    }
    // (passwords are hashed one record at a time, and the system collections hold sign-in data)
    if c.is_auth() || c.system {
        return Err(ApiError::bad_request(
            "Records can't be imported into auth or system collections.",
        ));
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Params {
    format: String,
    atomic: bool,
    realtime: bool,
}

/// The format asked for, or else said by the content type.
fn format_of(format: &str, content_type: &str) -> Result<Format, ApiError> {
    let content_type = content_type.split(';').next().unwrap_or_default().trim();
    match (format, content_type) {
        ("csv", _) | ("", "text/csv") => Ok(Format::Csv),
        ("ndjson", _) | ("", "application/x-ndjson" | "application/jsonl") => Ok(Format::Ndjson),
        _ => Err(ApiError::bad_request(
            "Say the format: ?format=csv or ?format=ndjson.",
        )),
    }
}

/// `POST /api/collections/{collection}/import` (superusers).
pub async fn handler(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    Query(params): Query<Params>,
    auth: RequestAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Report>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let c = super::api::find_collection(&core.registry(), &collection)?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let options = Options {
        format: format_of(&params.format, content_type)?,
        atomic: params.atomic,
        realtime: params.realtime,
    };
    import(&core, &c, body.into_data_stream(), options)
        .await
        .map(Json)
}

/// Imports the records of `input` into the collection.
pub async fn import<E: std::fmt::Display>(
    core: &Arc<Core>,
    c: &Collection,
    mut input: impl Stream<Item = Result<Bytes, E>> + Unpin,
    options: Options,
) -> Result<Report, ApiError> {
    check_target(c)?;
    let registry = core.registry();
    let mut client = core.db().get().await?;
    let realtime = if options.realtime {
        ""
    } else {
        "SET LOCAL slonbase.realtime = off; "
    };
    let tx = super::unit::begin_with(
        &mut client,
        &format!("{realtime}{}", crate::db::NO_STATEMENT_TIMEOUT),
    )
    .await?;

    let mut reader = Reader::new(options.format);
    let mut report = Report::default();
    let mut rows = Vec::with_capacity(CHUNK);
    let mut number = 0;
    keep_as_read(&tx, c).await?;
    loop {
        let chunk = match input.next().await {
            Some(Ok(chunk)) if chunk.is_empty() => continue,
            Some(Ok(chunk)) => Some(chunk),
            Some(Err(e)) => {
                return Err(ApiError::bad_request(format!(
                    "Failed to read the input: {e}"
                )));
            }
            None => None,
        };
        let end = chunk.is_none();
        let parsed = reader
            .push(c, chunk.as_deref().unwrap_or_default())
            .map_err(ApiError::bad_request)?;
        for body in parsed {
            number += 1;
            match body {
                Ok(body) => match record(c, &body) {
                    Ok(values) => rows.push(Row { number, values }),
                    Err(errors) => report.fail(number, errors.to_json()),
                },
                Err(message) => report.fail(number, row_error("validation_invalid", message)),
            }
            if rows.len() >= CHUNK {
                let mut chunk = std::mem::replace(&mut rows, Vec::with_capacity(CHUNK));
                check_relations(&tx, &registry, c, &mut chunk, &mut report).await?;
                load(&tx, &registry, c, chunk, &mut report).await?;
            }
        }
        if end {
            break;
        }
    }
    check_relations(&tx, &registry, c, &mut rows, &mut report).await?;
    load(&tx, &registry, c, rows, &mut report).await?;
    report.finish();

    if options.atomic && report.failed > 0 {
        tx.rollback().await?;
        report.imported = 0;
        return Ok(report);
    }
    tx.commit().await?;
    if !options.realtime {
        // no event says what changed: the other instances are told
        core.data_changed_everywhere_in(&client, &c.id).await;
    }
    let mut ledger = crate::ledger::Ledger::default();
    ledger.wrote_to(&c.id);
    ledger.apply(core, Ok(report)).await
}

/// Holds the collection's table until the import commits, so that its columns stay as `c` says,
/// and refuses one that changed since it was read: `COPY` would store a list as text in a field
/// that now takes one value.
async fn keep_as_read(tx: &Transaction<'_>, c: &Collection) -> Result<(), ApiError> {
    tx.batch_execute(&format!(
        "LOCK TABLE {} IN ROW EXCLUSIVE MODE",
        table_ref(&c.name)
    ))
    .await?;
    let stored = tx
        .query_opt(
            &format!(
                "SELECT {} FROM _slonbase.collections WHERE id = $1::text",
                crate::datetime::sql_format("updated")
            ),
            &[&c.id],
        )
        .await?;
    if stored.map(|row| row.get::<_, String>(0)).as_ref() != Some(&c.updated) {
        return Err(ApiError::concurrent_change(
            "the collection changed during an import".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn collection() -> Collection {
        serde_json::from_value(json!({
            "id": "pbc_items", "name": "items", "type": "base",
            "fields": [{ "name": "code", "type": "text" }],
        }))
        .unwrap()
    }

    /// What reading `input` in these pieces gives: a record's code, or its error.
    fn read(format: Format, pieces: &[&[u8]]) -> Vec<Result<String, String>> {
        let c = collection();
        let mut reader = Reader::new(format);
        let mut out = Vec::new();
        for piece in pieces.iter().chain([&&b""[..]]) {
            out.extend(reader.push(&c, piece).unwrap());
        }
        out.into_iter()
            .map(|row| row.map(|r| r["code"].as_str().unwrap().to_string()))
            .collect()
    }

    #[test]
    fn format_by_parameter_or_content_type() {
        assert_eq!(format_of("csv", "").unwrap(), Format::Csv);
        assert_eq!(
            format_of("ndjson", "text/csv").unwrap(),
            Format::Ndjson,
            "the parameter wins"
        );
        assert_eq!(
            format_of("", "text/csv; charset=utf-8").unwrap(),
            Format::Csv
        );
        assert_eq!(
            format_of("", "application/x-ndjson").unwrap(),
            Format::Ndjson
        );
        assert_eq!(format_of("", "application/jsonl").unwrap(), Format::Ndjson);
        assert!(format_of("", "application/json").is_err());
        assert!(format_of("xml", "text/csv").is_err());
    }

    #[test]
    fn rows_too_large_are_skipped_whatever_the_pieces() {
        let huge = vec![b'x'; MAX_ROW + 1];
        let ok = |code: &str| Ok(code.to_string());
        let too_large = Err(TOO_LARGE.to_string());

        let rows = read(
            Format::Ndjson,
            &[
                b"{\"code\":\"a\"}\n{\"code\":\"",
                &huge,
                &huge,
                b"\"}\n{\"code\":\"b\"}",
            ],
        );
        assert_eq!(rows, [ok("a"), too_large.clone(), ok("b")]);
        // (a line still too large at the end)
        let rows = read(Format::Ndjson, &[b"{\"code\":\"a\"}\n", &huge]);
        assert_eq!(rows, [ok("a"), too_large.clone()]);

        let wide = vec![b','; 3000];
        let rows = read(
            Format::Csv,
            &[b"code\na\n\"", &huge, &huge, b"\"\nb\n", &wide, b"\nc\n"],
        );
        let too_wide = Err("The row has too many columns.".to_string());
        assert_eq!(rows, [ok("a"), too_large, ok("b"), too_wide, ok("c")]);

        let mut reader = Reader::new(Format::Csv);
        assert!(reader.push(&collection(), &huge).is_err(), "a header");
    }

    #[test]
    fn the_report_keeps_the_first_rows() {
        let mut report = Report::default();
        for row in (1..=MAX_REPORTED as u64 + 10).rev() {
            report.fail(row, Map::new());
        }
        report.finish();
        assert_eq!(report.failed, MAX_REPORTED as u64 + 10);
        let rows: Vec<u64> = report.errors.iter().map(|e| e.row).collect();
        assert_eq!(rows, (1..=MAX_REPORTED as u64).collect::<Vec<_>>());
    }
}
