//! The dashboard's SQL console (`/api/sql`) and cron jobs (`/api/crons`).
//!
//! The console runs SQL a superuser enters, with the database role's privileges. On PostgreSQL
//! that can reach beyond slonbase's data (a superuser role can read server files or run
//! programs with `COPY ... PROGRAM`), so it's off unless the server is started with
//! `--sql-console`, and it only reads unless it's also started with `--sql-console-writes`:
//!
//! - **Read-only** (the default): one statement, which must be a read (`SELECT`, `WITH`, `SHOW`,
//!   `EXPLAIN`, `VALUES`, `TABLE`), in a `READ ONLY` transaction. The statement is prepared
//!   first, which PostgreSQL refuses for more than one, so `SELECT 1; COMMIT; DELETE ...` can't
//!   end the transaction and write.
//! - **Writes**: any statement or script, in one transaction that commits. A single statement
//!   that begins like a read is tried read-only first, and run again when it writes.
//!
//! Either way the rows come through a cursor, at most `maxRows` (5,000) and 16 MB of them, so a
//! large table is never loaded whole; statements stop after 30 s (5 s waiting for a lock); two
//! console queries run at a time per process; and each query gets a connection of its own that
//! is closed afterwards, so nothing it sets (`SET`, temporary tables, cursors) outlives it.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use futures_util::TryStreamExt as _;
use serde_json::{Value, json};
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::error::SqlState;

use crate::app::App;
use crate::auth::RequestAuth;
use crate::error::ApiError;
use crate::extract::JsonObject;

/// Rows a query returns unless it asks for fewer or more (`maxRows`).
const DEFAULT_ROWS: usize = 1000;
/// The most rows a query can ask for.
const MAX_ROWS: usize = 5000;
/// The most bytes of values a result holds; past it, the rows stop there (`truncated`).
const MAX_RESULT_BYTES: usize = 16 << 20;
pub(crate) const MAX_QUERY_LENGTH: usize = 20_000;
const STATEMENT_TIMEOUT_SECONDS: u32 = 30;
const LOCK_TIMEOUT_SECONDS: u32 = 5;
/// Statements the read-only console runs.
pub(crate) const READ_KEYWORDS: &[&str] = &["SELECT", "WITH", "SHOW", "EXPLAIN", "VALUES", "TABLE"];
/// Reads whose rows come through a cursor (`SHOW` and `EXPLAIN` can't be declared as one, and
/// answer a few rows anyway).
const CURSOR_KEYWORDS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE"];
const CURSOR_PREFIX: &str = "DECLARE slonbase_console NO SCROLL CURSOR FOR ";

/// Console queries running at once in this process.
static RUNNING: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| tokio::sync::Semaphore::new(2));

fn disabled() -> ApiError {
    ApiError::forbidden(
        "The SQL console is disabled. Start slonbase with --sql-console \
         (or SLONBASE_SQL_CONSOLE=true) to enable it.",
    )
}

/// `GET /api/sql`: whether the console is on, whether it may write, and its limits.
pub async fn info(State(app): State<Arc<App>>, auth: RequestAuth) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    Ok(Json(json!({
        "enabled": core.sql_console,
        "writes": core.sql_console && core.sql_console_writes,
        "defaultRows": DEFAULT_ROWS,
        "maxRows": MAX_ROWS,
        "maxQueryLength": MAX_QUERY_LENGTH,
        "timeoutSeconds": STATEMENT_TIMEOUT_SECONDS,
        "readStatements": READ_KEYWORDS,
    })))
}

/// The first keyword of a statement, upper-cased, after leading spaces, comments and brackets.
pub(crate) fn first_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, r)| r);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = skip_block_comment(after);
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// What follows a block comment whose opening `/*` was just read. PostgreSQL's comments nest
/// (`/* outer /* inner */ still the comment */`); one that isn't closed runs to the end.
fn skip_block_comment(sql: &str) -> &str {
    let mut depth = 1;
    let mut rest = sql;
    while depth > 0 {
        let (open, close) = (rest.find("/*"), rest.find("*/"));
        match (open, close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                rest = &rest[o + 2..];
            }
            (_, Some(c)) => {
                depth -= 1;
                rest = &rest[c + 2..];
            }
            _ => return "",
        }
    }
    rest
}

/// Line and column (from 1) of a character position (from 1) in `sql`.
fn line_column(sql: &str, position: usize) -> (usize, usize) {
    let before: String = sql.chars().take(position.saturating_sub(1)).collect();
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, column)
}

/// PostgreSQL's error as the console shows it: the message, where in the query, and its hint.
/// `offset` is how many characters were put before the query (the cursor's declaration).
fn query_error(e: &tokio_postgres::Error, sql: &str, offset: usize) -> ApiError {
    let Some(db) = e.as_db_error() else {
        return ApiError::bad_request(format!("Failed to execute query. Raw error:\n{e}"));
    };
    let mut message = format!("Failed to execute query. Raw error:\n{}", db.message());
    let mut data = serde_json::Map::new();
    if let Some(tokio_postgres::error::ErrorPosition::Original(position)) = db.position() {
        let position = (*position as usize).saturating_sub(offset);
        if position > 0 {
            let (line, column) = line_column(sql, position);
            message.push_str(&format!(" (line {line}, column {column})"));
            data.insert("line".into(), json!(line));
            data.insert("column".into(), json!(column));
        }
    }
    if let Some(hint) = db.hint() {
        message.push_str(&format!("\nHint: {hint}"));
    }
    data.insert("code".into(), json!(db.code().code()));
    let mut err = ApiError::bad_request(message);
    err.data = data;
    err
}

/// The rows of a simple-protocol answer: the last statement's columns and rows, stopped at
/// `max_rows` and `MAX_RESULT_BYTES` (`truncated`), and the rows the last command affected.
struct Collected {
    columns: Vec<String>,
    rows: Vec<Value>,
    truncated: bool,
    affected: u64,
}

/// Reads a simple-protocol answer as it arrives, keeping only what is shown: the rows past the
/// limits are dropped as they come, so a large result is never held whole.
async fn collect(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    max_rows: usize,
) -> Result<Collected, tokio_postgres::Error> {
    let mut out = Collected {
        columns: vec![],
        rows: vec![],
        truncated: false,
        affected: 0,
    };
    let mut bytes = 0usize;
    let mut messages = std::pin::pin!(tx.client().simple_query_raw(sql).await?);
    while let Some(message) = messages.try_next().await? {
        match message {
            SimpleQueryMessage::RowDescription(description) => {
                // the last statement's result is the one shown
                out.rows.clear();
                out.truncated = false;
                bytes = 0;
                out.columns = description.iter().map(|c| c.name().to_string()).collect();
            }
            SimpleQueryMessage::Row(row) => {
                if out.truncated {
                    continue;
                }
                let size: usize = (0..row.len()).map(|i| row.get(i).map_or(4, str::len)).sum();
                if out.rows.len() >= max_rows || bytes + size > MAX_RESULT_BYTES {
                    out.truncated = true;
                    continue;
                }
                bytes += size;
                out.rows.push(Value::Array(
                    (0..row.len())
                        .map(|i| row.get(i).map_or(Value::Null, |v| Value::String(v.into())))
                        .collect(),
                ));
            }
            SimpleQueryMessage::CommandComplete(count) => out.affected = count,
            _ => {}
        }
    }
    Ok(out)
}

/// Whether PostgreSQL's error has this SQLSTATE and was raised by this function of its source:
/// unlike the message, neither is translated (`lc_messages`).
fn raised_by(e: &tokio_postgres::Error, code: &SqlState, routine: &str) -> bool {
    e.as_db_error()
        .is_some_and(|d| d.code() == code && d.routine() == Some(routine))
}

/// `POST /api/sql` (`{"query", "maxRows"?}`), superusers only.
pub async fn run(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    if !core.sql_console {
        return Err(disabled());
    }
    let query = body
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if query.is_empty() || query.chars().count() > MAX_QUERY_LENGTH {
        let mut errors = crate::validation::Errors::new();
        errors.invalid(
            "query",
            format!("Must be between 1 and {MAX_QUERY_LENGTH} characters."),
        );
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    let max_rows = body
        .get("maxRows")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_ROWS, |n| (n as usize).clamp(1, MAX_ROWS));
    execute(&core, &query, max_rows).await.map(Json)
}

/// Runs a statement under the console's policy: the console must be on, a read-only console
/// runs reads only, the statement runs as the console's role, with its time limits, and at most
/// two at a time. Also used by the dashboard's SQL cron jobs, so they can do what the console
/// can and nothing more.
pub(crate) async fn execute(
    core: &Arc<crate::core::Core>,
    query: &str,
    max_rows: usize,
) -> Result<Value, ApiError> {
    if !core.sql_console {
        return Err(disabled());
    }
    let query = query.trim();
    let writes = core.sql_console_writes;
    let keyword = first_keyword(query);
    let is_read = READ_KEYWORDS.contains(&keyword.as_str());
    if !writes && !is_read {
        return Err(ApiError::forbidden(format!(
            "The SQL console is read-only: it runs {} statements. Start slonbase with \
             --sql-console-writes (or SLONBASE_SQL_CONSOLE_WRITES=true) to change data.",
            READ_KEYWORDS.join(", ")
        )));
    }
    let Ok(_permit) = RUNNING.try_acquire() else {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Two console queries are already running. Try again when one finishes.",
        ));
    };

    let mut client = console_client(core).await?;
    let outcome = run_on(&mut client, core, query, &keyword, writes, max_rows).await;
    // the query may have changed the session (SET, temporary tables): close the connection
    // rather than hand it to another request
    let _ = deadpool_postgres::Object::take(client);
    outcome
}

/// `SET LOCAL ROLE` to the console's role (`--sql-console-role`), when one is set: what the
/// console runs, and every other SQL a superuser writes (a view's query, tried or saved), runs
/// with that role's privileges.
pub(crate) fn console_role(core: &crate::core::Core) -> Option<String> {
    // (with a login of its own, nothing is switched: the connection already is that login)
    if core.sql_console_pool.is_some() {
        return None;
    }
    role_switch(core)
}

/// `SET LOCAL ROLE` to `sql_console_role`, whether or not the console has a login of its own:
/// a collections import checks its new view queries inside its own transaction, where the
/// console's connections can't see the collections it creates, so it can only switch roles.
pub(crate) fn role_switch(core: &crate::core::Core) -> Option<String> {
    core.sql_console_role.as_deref().map(|role| {
        format!(
            "SET LOCAL ROLE {}",
            crate::filter::compile::quote_ident(role)
        )
    })
}

/// Whether the console's statements, and a view query's checks, are confined: to a role
/// (`sql_console_role`) or to a login of its own (`sql_console_url`).
pub(crate) fn confined(core: &crate::core::Core) -> bool {
    core.sql_console_role.is_some() || core.sql_console_pool.is_some()
}

/// A connection for what the console runs: one of the console's login when it has one, else
/// one of the installation's pool.
pub(crate) async fn console_client(
    core: &crate::core::Core,
) -> Result<deadpool_postgres::Object, ApiError> {
    match &core.sql_console_pool {
        Some(pool) => pool.get().await.map_err(ApiError::from),
        None => core.db().get().await.map_err(ApiError::from),
    }
}

/// Whether the transaction has changed anything (it has an id only then).
async fn wrote(tx: &deadpool_postgres::Transaction<'_>) -> Result<bool, tokio_postgres::Error> {
    let row = tx
        .query_one("SELECT pg_current_xact_id_if_assigned() IS NOT NULL", &[])
        .await?;
    Ok(row.get(0))
}

async fn run_on(
    client: &mut deadpool_postgres::Object,
    core: &Arc<crate::core::Core>,
    query: &str,
    keyword: &str,
    writes: bool,
    max_rows: usize,
) -> Result<Value, ApiError> {
    let failed = |e: tokio_postgres::Error| query_error(&e, query, 0);
    // the limits are per transaction (`SET LOCAL`), so nothing is left on a connection that a
    // pooler in transaction mode hands to someone else
    let mut limits = format!(
        "SET LOCAL search_path = slonbase, public; \
         SET LOCAL statement_timeout = '{STATEMENT_TIMEOUT_SECONDS}s'; \
         SET LOCAL lock_timeout = '{LOCK_TIMEOUT_SECONDS}s'"
    );
    // a role with fewer privileges than slonbase's own, for the console only
    if let Some(set_role) = console_role(core) {
        limits.push_str("; ");
        limits.push_str(&set_role);
    }
    // one statement or several: PostgreSQL prepares only one (and the columns' types come with it)
    let prepared = {
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(failed)?;
        tx.batch_execute(&limits)
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        let prepared = tx.prepare(query).await;
        let _ = tx.rollback().await;
        prepared
    };
    let statement = match prepared {
        Ok(statement) => Some(statement),
        Err(e) => {
            let several = raised_by(&e, &SqlState::SYNTAX_ERROR, "exec_parse_message");
            if !several {
                return Err(failed(e));
            }
            if !writes {
                return Err(ApiError::forbidden(
                    "The SQL console is read-only: it runs one statement at a time. Start \
                     slonbase with --sql-console-writes (or SLONBASE_SQL_CONSOLE_WRITES=true) to \
                     run scripts.",
                ));
            }
            None
        }
    };
    let types: Vec<String> = statement.as_ref().map_or(vec![], |s| {
        s.columns()
            .iter()
            .map(|c| c.type_().name().to_string())
            .collect()
    });

    // with writes off every transaction is read-only. With writes on a statement runs once, in a
    // writable one (running it a second time would repeat what a rollback doesn't undo, such as
    // a function's HTTP call); one that reads by its first word is kept only if it wrote
    let reads = statement.is_some() && READ_KEYWORDS.contains(&keyword);
    let mut through_cursor = statement.is_some() && CURSOR_KEYWORDS.contains(&keyword);
    let started = Instant::now();
    let read_only;
    let collected = loop {
        let tx = client
            .build_transaction()
            .read_only(!writes)
            .start()
            .await
            .map_err(failed)?;
        // (what an automation's statement writes is marked as its own)
        crate::origin::mark(&tx).await.map_err(failed)?;
        tx.batch_execute(&limits)
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        let ran = if through_cursor {
            // through a cursor, so only the rows shown are read (the query is one statement:
            // the declaration can't carry another)
            let body = query.trim_end().trim_end_matches(';');
            match tx.batch_execute(&format!("{CURSOR_PREFIX}{body}")).await {
                Ok(()) => {
                    let fetch = format!("FETCH FORWARD {} FROM slonbase_console", max_rows + 1);
                    collect(&tx, &fetch, max_rows).await.map_err(|e| (e, 0))
                }
                Err(e) => {
                    // (the statement was prepared, so nothing is wrong with its syntax as a
                    // statement, and nothing of it has run: it is one a cursor can't hold)
                    if writes {
                        tx.rollback().await.map_err(failed)?;
                        through_cursor = false;
                        continue;
                    }
                    // `WITH x AS (DELETE ...) SELECT`
                    if raised_by(
                        &e,
                        &SqlState::FEATURE_NOT_SUPPORTED,
                        "transformDeclareCursorStmt",
                    ) {
                        return Err(ApiError::forbidden(
                            "The SQL console is read-only: this statement changes data. Start \
                             slonbase with --sql-console-writes (or \
                             SLONBASE_SQL_CONSOLE_WRITES=true) to change data.",
                        ));
                    }
                    Err((e, CURSOR_PREFIX.chars().count()))
                }
            }
        } else {
            collect(&tx, query, max_rows).await.map_err(|e| (e, 0))
        };
        let mut collected = match ran {
            Ok(collected) => collected,
            Err((e, offset)) => return Err(query_error(&e, query, offset)),
        };
        // a cursor runs its query only as far as it is read: with writes on, the rest is run
        // too, or a function would have written for the rows shown only
        if writes && through_cursor && collected.truncated {
            tx.batch_execute("SAVEPOINT slonbase_rest")
                .await
                .map_err(failed)?;
            match tx
                .execute("MOVE FORWARD ALL FROM slonbase_console", &[])
                .await
            {
                Ok(rest) => collected.affected += rest,
                Err(e) => {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT slonbase_rest")
                        .await
                        .map_err(failed)?;
                    // (a read that is too long to finish still answers with its rows; any other
                    // failure is the statement's, which may have done what a rollback leaves,
                    // as `nextval` does)
                    if e.code() != Some(&SqlState::QUERY_CANCELED)
                        || wrote(&tx).await.map_err(failed)?
                    {
                        return Err(query_error(&e, query, 0));
                    }
                }
            }
        }
        read_only = !writes || (reads && !wrote(&tx).await.map_err(failed)?);
        if read_only {
            tx.rollback().await.map_err(failed)?;
        } else {
            tx.commit().await.map_err(failed)?;
            // a write, perhaps a TRUNCATE, which the realtime triggers don't see
            let mut ledger = crate::ledger::Ledger::default();
            ledger.changed_unreported();
            ledger.apply_on(core, Some(&*client), Ok(())).await?;
        }
        break collected;
    };
    let exec_time = started.elapsed().as_millis() as u64;
    let columns: Vec<Value> = collected
        .columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            json!({ "name": name, "type": types.get(i).cloned().unwrap_or_default(), "nullable": true })
        })
        .collect();
    Ok(json!({
        "execTime": exec_time,
        "affectedRows": if read_only { 0 } else { collected.affected },
        "columns": columns,
        "rows": collected.rows,
        "truncated": collected.truncated,
        "maxRows": max_rows,
        "readOnly": read_only,
    }))
}

/// The automatic backup job's id (PocketBase's).
const AUTO_BACKUP_JOB: &str = "__pbAutoBackup__";

/// `GET /api/crons`: the scheduled jobs (the automatic backup, when configured).
pub async fn crons(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let role = crate::services::access::role(&core, &auth)?;
    let client = core.db().get().await?;
    let mut last = crate::jobs::last_runs(&client, crate::jobs::CRON)
        .await
        .map_err(ApiError::internal)?;
    let backups = crate::jobs::last_runs(&client, crate::jobs::BACKUP)
        .await
        .map_err(ApiError::internal)?;
    let now = chrono::Utc::now();
    let tz = core.settings().timezone();
    let describe = |id: &str, expression: &str, kind: &str, last: Option<Value>| {
        let next = crate::cron::Schedule::parse(expression)
            .and_then(|s| s.next_after(&now, tz))
            .map(|t| crate::datetime::format(&t));
        json!({
            "id": id,
            "expression": expression,
            "description": crate::cron::Schedule::describe(expression),
            "timezone": tz.name(),
            "next": next,
            "kind": kind,
            "lastRun": last,
        })
    };
    let cron = core.settings().backups.cron.trim().to_string();
    let mut jobs = Vec::new();
    if !cron.is_empty() {
        jobs.push(describe(
            AUTO_BACKUP_JOB,
            &cron,
            "backup",
            backups.get("auto").cloned(),
        ));
    }
    for job in core.hooks.crons() {
        jobs.push(describe(
            &job.id,
            &job.expression,
            "hook",
            last.remove(&job.id),
        ));
    }
    let settings = core.settings();
    for job in &settings.cron_jobs {
        if role == crate::roles::Role::Viewer {
            if let Some(run) = last.get_mut(&job.id) {
                crate::jobs::hide_job_error(run);
            }
        }
        jobs.push(crate::cron_jobs::listed(
            job,
            tz,
            now,
            last.remove(&job.id),
            role,
        ));
    }
    Ok(Json(Value::Array(jobs)))
}

/// `POST /api/crons/{id}`: runs a job now.
pub async fn run_cron(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    auth: RequestAuth,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let core = app.core()?;
    auth.require_superuser()?;
    if let Some(job) = core.hooks.crons().iter().find(|j| j.id == id) {
        // in the background (like PocketBase), on a queue worker
        crate::hooks::enqueue_cron(&core, &job.id, "manual", "", None)
            .await
            .map_err(ApiError::internal)?;
        return Ok(axum::http::StatusCode::NO_CONTENT.into_response());
    }
    if let Some(def) = core.settings().cron_jobs.iter().find(|j| j.id == id) {
        // a saved SQL statement runs with the console's reach: only owners start it by hand
        if crate::automations::runs_sql(def) {
            crate::roles::require_sql(&core, &auth, "Only owners can run SQL jobs.")?;
        }
        // in the background, on a queue worker
        crate::cron_jobs::enqueue(&core, def, "manual", "", None)
            .await
            .map_err(ApiError::internal)?;
        return Ok(axum::http::StatusCode::NO_CONTENT.into_response());
    }
    if id != AUTO_BACKUP_JOB || core.settings().backups.cron.trim().is_empty() {
        return Err(ApiError::not_found());
    }
    crate::backups::run_auto_backup_recorded(&core, "manual").await?;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_keywords() {
        assert_eq!(first_keyword("select 1"), "SELECT");
        assert_eq!(
            first_keyword("  -- a note\n  /* and */ (SELECT 1)"),
            "SELECT"
        );
        assert_eq!(
            first_keyword("with x as (select 1) select * from x"),
            "WITH"
        );
        assert_eq!(first_keyword("/* unterminated"), "");
        // comments nest, as in PostgreSQL
        assert_eq!(
            first_keyword("/* outer /* inner */ still a comment */ delete from t"),
            "DELETE"
        );
        assert_eq!(first_keyword("/* a /* b /* c */ */ */select 1"), "SELECT");
        assert_eq!(first_keyword("/* a /* b */ not closed"), "");
        assert_eq!(first_keyword("delete from t"), "DELETE");
    }

    #[test]
    fn line_columns() {
        assert_eq!(line_column("SELECT x", 8), (1, 8));
        assert_eq!(line_column("SELECT\n  *\nFROM nope", 17), (3, 6));
    }
}
