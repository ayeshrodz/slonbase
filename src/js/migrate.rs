//! JavaScript migrations, compatible with PocketBase's `pb_migrations`: `*.js` files that
//! call `migrate((app) => { ... }, (app) => { ... })`, applied in file name order.
//!
//! Each migration runs in a transaction of its own, so it applies completely or not at all.
//! The database calls it makes (`app.save()`, `app.findRecordById()`, `app.db()`, ...) run
//! in that transaction: on a dedicated JavaScript runtime, the native calls are routed to
//! the transaction's task. Every call runs in a savepoint, so a failed call that the
//! migration catches leaves the transaction usable. Applied files are kept in
//! `_slonbase.app_migrations`; an advisory lock makes several instances apply each once.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use deadpool_postgres::Transaction;
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use serde_json::{Value, json};

use super::native::{Args, bad, internal, take_files};
use super::{PRELUDE, Shared};
use crate::collections::api::to_json as collection_json;
use crate::collections::model::Collection;
use crate::collections::store::{self, Registry};
use crate::core::Core;
use crate::error::ApiError;
use crate::ledger::Ledger;
use crate::records::service;
use crate::records::txtask::{BoxFuture, TxHandle};
use crate::records::unit::HookWrites;
use crate::settings::Settings;

/// Advisory lock key for applying migrations ("slonmigr" in ASCII).
const MIGRATIONS_LOCK_KEY: i64 = 0x736c_6f6e_6d69_6772;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Up,
    Down,
}

/// What the migration running on this thread sees and changed.
#[derive(Clone)]
pub(super) struct TxContext {
    core: Arc<Core>,
    tx: TxHandle,
    state: Arc<Mutex<TxState>>,
    /// What the calls made by handlers of this transaction's own calls (the model hooks of a
    /// record it saves) keep, until the call that ran them is done.
    kept: Arc<std::sync::Mutex<Ledger>>,
    /// This is the context of such a handler.
    nested: bool,
    /// A migration file is being applied or reverted, which may hold what an earlier release
    /// saved.
    replay: bool,
    /// `hooks.db_wait_seconds`: the longest a call may take (a hook's transaction only).
    db_wait: Option<std::time::Duration>,
}

/// What the transaction sees of the collections and settings it changed, and how it is going.
/// (What is to be done once it ends is in its [`Ledger`].)
struct TxState {
    /// The collections as the transaction sees them.
    registry: Arc<Registry>,
    /// The settings, once the migration saved them.
    settings: Option<Settings>,
    /// Why the transaction was ended before its function was done (a call took too long).
    failed: Option<ApiError>,
    /// The commit was cut short after COMMIT was sent: whether it took effect is not known, so
    /// the files are left as they are.
    commit_unknown: bool,
    /// The registry generation the staged registry started from.
    base_generation: u64,
    /// The collections were compared with the stored ones under the schema lock (see
    /// `schema_unchanged`).
    schema_checked: bool,
    /// The transaction holds the schema lock, also when that comparison failed.
    schema_locked: bool,
}

/// What a savepoint's rollback brings back of [`TxState`].
struct StateMark {
    registry: Arc<Registry>,
    settings: Option<Settings>,
    /// (a check made inside a savepoint that is rolled back is undone with it: the lock it took
    /// is released by the rollback, so the check is made again)
    schema_checked: bool,
    schema_locked: bool,
}

/// `sql` without the space and the comments (`--` to the end of the line, `\n` or `\r`, and
/// `/* */`, which nest in PostgreSQL) it starts with.
fn skip_space_and_comments(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        // (empty statements too: `;COMMIT` is one statement to the server)
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ';');
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.find(['\n', '\r']).map_or("", |at| &after[at..]);
        } else if let Some(after) = rest.strip_prefix("/*") {
            let (mut depth, mut chars) = (1, after.char_indices().peekable());
            let mut end = after.len();
            while let Some((i, c)) = chars.next() {
                match (c, chars.peek().map(|(_, n)| *n)) {
                    ('/', Some('*')) => {
                        depth += 1;
                        chars.next();
                    }
                    ('*', Some('/')) => {
                        depth -= 1;
                        chars.next();
                        if depth == 0 {
                            end = i + 2;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = &after[end.min(after.len())..];
        } else {
            return rest;
        }
    }
}

/// The first word of a statement that begins, ends or splits a transaction (`BEGIN`, `COMMIT`,
/// `SAVEPOINT`, `PREPARE TRANSACTION`, ...), after leading space and SQL comments.
fn transaction_control(sql: &str) -> Option<String> {
    let word = |text: &str| {
        let end = text
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(text.len());
        (!text[..end].is_empty()).then(|| text[..end].to_ascii_uppercase())
    };
    let rest = skip_space_and_comments(sql);
    let first = word(rest)?;
    match first.as_str() {
        "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK" | "ABORT" | "SAVEPOINT" | "RELEASE" => {
            Some(first)
        }
        "PREPARE" => {
            let after = skip_space_and_comments(&rest[first.len()..]);
            (word(after).as_deref() == Some("TRANSACTION")).then(|| "PREPARE TRANSACTION".into())
        }
        _ => None,
    }
}

impl TxState {
    fn mark(&self) -> StateMark {
        StateMark {
            registry: self.registry.clone(),
            settings: self.settings.clone(),
            schema_checked: self.schema_checked,
            schema_locked: self.schema_locked,
        }
    }

    /// Forgets what a call that was rolled back staged: the collections and settings it changed.
    fn rewind(&mut self, mark: StateMark) {
        self.registry = mark.registry;
        self.settings = mark.settings;
        self.schema_checked = mark.schema_checked;
        self.schema_locked = mark.schema_locked;
    }
}

/// Moves what a nested call recorded to `kept` when its future is dropped before it is done (the
/// transaction was ended by a timeout), so that the files it stored are still settled.
struct KeepOnDrop<'a> {
    effects: &'a mut Ledger,
    kept: Arc<std::sync::Mutex<Ledger>>,
    nested: bool,
    done: bool,
}

impl Drop for KeepOnDrop<'_> {
    fn drop(&mut self) {
        if self.nested && !self.done {
            // (never held across an await, so this waits for another call's brief hold at most,
            // and can't fail: nothing a stopped call stored is left out of the settlement)
            kept_files(&self.kept).append(std::mem::take(self.effects));
        }
    }
}

/// What the handlers of a call kept. The lock is only ever held for a few lines, never across an
/// await (the files are taken out first, and removed after it is released).
fn kept_files(kept: &std::sync::Mutex<Ledger>) -> std::sync::MutexGuard<'_, Ledger> {
    kept.lock().unwrap_or_else(|e| e.into_inner())
}

/// Files taken out of what a call kept, to be removed: the ones not yet removed go back when it
/// is stopped midway, so that the transaction's end settles them.
struct Doomed {
    files: Vec<crate::records::files::NewFile>,
    kept: Arc<std::sync::Mutex<Ledger>>,
}

impl Drop for Doomed {
    fn drop(&mut self) {
        if !self.files.is_empty() {
            kept_files(&self.kept).keep_files(std::mem::take(&mut self.files));
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<TxContext>> = const { RefCell::new(None) };
}

tokio::task_local! {
    /// The transaction a call is running in, which the handlers it runs join.
    static IN_CALL: TxContext;
}

/// The transaction of the call this task is running, for the handlers it starts.
pub(super) fn in_call() -> Option<TxContext> {
    IN_CALL.try_with(Clone::clone).ok()
}

/// The [`TxState`] of a transaction that writes are lent to: a batch runs several in one, and
/// what the hooks of one saw and locked holds for those of the next.
#[derive(Clone, Default)]
pub(crate) struct LentState(Arc<std::sync::OnceLock<Arc<Mutex<TxState>>>>);

/// Runs `work`, a write in `tx`, so that the database calls of the handlers it starts (its
/// model hooks) run in that transaction. What those calls did is left in `writes`, for the
/// write's owner to act on once the transaction has ended.
pub(crate) async fn lend<F: std::future::Future>(
    core: &Arc<Core>,
    tx: &Transaction<'_>,
    writes: &HookWrites,
    work: F,
) -> F::Output {
    let (handle, lent) = TxHandle::lent();
    let mut ctx = TxContext {
        kept: writes.ledger.clone(),
        // (what a call did is handed to `writes` as soon as it is done)
        nested: true,
        ..TxContext::new(
            core,
            handle,
            core.registry_generation(),
            core.registry(),
            None,
        )
    };
    ctx.state = writes.state.0.get_or_init(|| ctx.state.clone()).clone();
    lent.serve(tx, IN_CALL.scope(ctx, work)).await
}

/// Makes the transaction of a call the one the database calls of this thread run in (a
/// handler that the call started), or none.
pub(super) fn set_current(ctx: Option<TxContext>) {
    CURRENT.with(|c| *c.borrow_mut() = ctx);
}

/// The migration running on this thread, if any.
pub(super) fn current() -> Option<TxContext> {
    CURRENT.with(|c| c.borrow().clone())
}

/// What a timeout's error says while the server isn't shown to have ended the transaction.
const UNCONFIRMED: &str = "the transaction's rollback is not confirmed yet: the server ends it \
                           when the running statement returns.";

fn db_error(e: tokio_postgres::Error) -> ApiError {
    let message = e
        .as_db_error()
        .map(|db| db.message().to_string())
        .unwrap_or_else(|| e.to_string());
    ApiError::bad_request(message)
}

impl TxContext {
    fn new(
        core: &Arc<Core>,
        tx: TxHandle,
        generation: u64,
        registry: Arc<Registry>,
        db_wait: Option<std::time::Duration>,
    ) -> Self {
        TxContext {
            core: core.clone(),
            tx,
            state: Arc::new(Mutex::new(TxState {
                registry,
                settings: None,
                failed: None,
                commit_unknown: false,
                base_generation: generation,
                schema_checked: false,
                schema_locked: false,
            })),
            kept: Arc::default(),
            nested: false,
            replay: false,
            db_wait,
        }
    }

    fn registry(&self) -> Arc<Registry> {
        self.state.lock().expect("state lock").registry.clone()
    }

    /// Fails when the collections were changed elsewhere since the transaction started: what it
    /// holds of them is out of date, and a collection written from it could undo that change.
    /// Checked against the database, under the schema lock the write takes anyway: a writer
    /// that holds the lock is waited for, so what it commits is seen (the collections in memory
    /// may not have caught up with a commit from another instance). What the transaction itself
    /// staged is part of what it sees; collections installed again with the same content are no
    /// change. Once checked, nobody else can change the collections until the transaction ends.
    fn schema_unchanged(&self, handle: &tokio::runtime::Handle) -> Result<(), ApiError> {
        if self.state.lock().expect("state lock").schema_checked {
            return Ok(());
        }
        let key = self.core.secrets_key_owned();
        let stored = self.run(handle, move |tx, _| {
            Box::pin(async move {
                // (another schema change may hold the lock for as long as it takes)
                let bound = crate::db::lift_statement_timeout(tx)
                    .await
                    .map_err(db_error)?;
                tx.execute(
                    "SELECT pg_advisory_xact_lock($1)",
                    &[&crate::migrations::SCHEMA_LOCK_KEY],
                )
                .await
                .map_err(internal)?;
                let stored = crate::collections::store::load_with(tx, key.as_deref())
                    .await
                    .map_err(internal)?;
                crate::db::restore_statement_timeout(tx, &bound)
                    .await
                    .map_err(db_error)?;
                Ok(stored)
            })
        })?;
        let mut state = self.state.lock().expect("state lock");
        // (held until the transaction ends, or the savepoint it was taken in is rolled back,
        // whatever the comparison below says)
        state.schema_locked = true;
        let staged = &state.registry;
        let same = stored.all().len() == staged.all().len()
            && stored.all().iter().all(|c| staged.by_id(&c.id) == Some(c));
        if !same {
            return Err(bad(
                "The collections were changed while the transaction was running; the \
                 collection wasn't written. Run it again.",
            ));
        }
        state.schema_checked = true;
        Ok(())
    }

    pub(super) fn collection(&self, id_or_name: &str) -> Result<Arc<Collection>, ApiError> {
        self.registry().get(id_or_name).cloned().ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "Missing collection context.",
            )
        })
    }

    /// All values of a record as the transaction sees it, secrets included.
    pub(super) fn stored_values(
        &self,
        handle: &tokio::runtime::Handle,
        collection: &str,
        id: &str,
    ) -> Result<serde_json::Map<String, Value>, ApiError> {
        let c = self.collection(collection)?;
        let id = id.to_string();
        self.run(handle, move |tx, _| {
            Box::pin(async move {
                crate::records::store::find_by_id(tx, &c, &id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(ApiError::not_found)
            })
        })
    }

    fn settings(&self) -> Settings {
        let state = self.state.lock().expect("state lock");
        match &state.settings {
            Some(s) => s.clone(),
            None => self.core.settings().as_ref().clone(),
        }
    }

    /// Runs `f` in the migration's transaction, in a savepoint that's rolled back if it fails:
    /// the files it stored are removed then, and what it added to the effects forgotten.
    /// The handlers it starts (model hooks) run their database calls in the transaction too.
    fn run<T, F>(&self, handle: &tokio::runtime::Handle, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a Transaction<'a>,
                &'a mut Ledger,
            ) -> BoxFuture<'a, Result<T, ApiError>>
            + Send
            + 'static,
    {
        if let Some(err) = self.failed() {
            return Err(err);
        }
        let core = self.core.clone();
        let kept = self.kept.clone();
        let state = self.state.clone();
        let nested = self.nested;
        let for_handlers = TxContext {
            nested: true,
            ..self.clone()
        };
        // (the handlers this call starts are one level below the one that made it, though the
        // call runs on the transaction's task)
        let depth = crate::nest::current();
        let call = self.tx.run(move |tx, effects| {
            Box::pin(crate::nest::scope(
                depth,
                IN_CALL.scope(for_handlers, async move {
                    static NEXT: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    // (a name of its own: a nested call that failed must not leave its savepoint
                    // for the rollback of the call that ran it to find)
                    let savepoint = format!(
                        "slonbase_call_{}",
                        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    let mut own = KeepOnDrop {
                        effects,
                        kept: kept.clone(),
                        nested,
                        done: false,
                    };
                    let (mark, kept_mark) = (own.effects.mark(), kept_files(&kept).mark());
                    let staged = state.lock().expect("state lock").mark();
                    // (no transaction in progress: something ended it, and what it did is not known)
                    let lost = |e: &tokio_postgres::Error| {
                        if e.code()
                            == Some(&tokio_postgres::error::SqlState::NO_ACTIVE_SQL_TRANSACTION)
                        {
                            state.lock().expect("state lock").commit_unknown = true;
                        }
                    };
                    tx.batch_execute(&format!("SAVEPOINT {savepoint}"))
                        .await
                        .inspect_err(lost)
                        .map_err(db_error)?;
                    // (`f` records what it did, collections and settings included, before the
                    // savepoint is released: if the release or the rollback to it fails, the call
                    // fails and what it recorded is kept, but the transaction can't commit then (the
                    // connection is gone or the transaction ended), so it is applied only as a
                    // transaction that failed, which acts on none of it, or as one whose commit isn't
                    // known, which reads the collections and settings again from the database)
                    let result = f(tx, &mut *own.effects).await;
                    let end = if result.is_ok() {
                        format!("RELEASE SAVEPOINT {savepoint}")
                    } else {
                        format!("ROLLBACK TO SAVEPOINT {savepoint}; RELEASE SAVEPOINT {savepoint}")
                    };
                    tx.batch_execute(&end)
                        .await
                        .inspect_err(lost)
                        .map_err(db_error)?;
                    if result.is_err() {
                        // (what the handlers of the call kept was rolled back with it: forgotten
                        // under the lock, its files removed once it is let go)
                        let mut doomed = Doomed {
                            files: kept_files(&kept).rewind_forgetting_files(&kept_mark),
                            kept: kept.clone(),
                        };
                        crate::records::files::discard_from(&core.storage(), &mut doomed.files, 0)
                            .await;
                        own.effects.rewind(&core, &mark).await;
                        state.lock().expect("state lock").rewind(staged);
                    } else if nested {
                        // (this call's own effects wait for the call that started the handler)
                        kept_files(&kept).append(std::mem::take(own.effects));
                    } else {
                        own.effects.append(std::mem::take(&mut *kept_files(&kept)));
                    }
                    own.done = true;
                    result
                }),
            ))
        });
        match self.db_wait {
            None => handle.block_on(call),
            Some(limit) => match handle.block_on(async { tokio::time::timeout(limit, call).await })
            {
                Err(_) => Err(self.timed_out(handle, limit)),
                // a call that ran a handler whose own call timed out (whichever wait ran out
                // first) fails because the transaction was ended: it says so, once what the end
                // shows is known, not what the end did to it ("the transaction ended early")
                Ok(Err(_)) if self.failed().is_some() => Err(handle.block_on(self.settled(limit))),
                Ok(result) => result,
            },
        }
    }

    /// The error every call fails with once a timeout ended the transaction.
    fn failed(&self) -> Option<ApiError> {
        self.state.lock().expect("state lock").failed.clone()
    }

    /// A call took longer than `hooks.db_wait_seconds`: the transaction ends here, and every call
    /// after it fails. The error says rolled back only when the server was shown to have ended
    /// the session (a write that is dropped may still go through, which the rollback undoes).
    fn timed_out(&self, handle: &tokio::runtime::Handle, limit: std::time::Duration) -> ApiError {
        handle.block_on(self.end_after_timeout(limit))
    }

    /// Ends the transaction of a call that took longer than `limit` (or of a commit that did):
    /// kills it, waits for its session to be gone, and returns the error that says what is known.
    async fn end_after_timeout(&self, limit: std::time::Duration) -> ApiError {
        let error = |what: &str| {
            bad(format!(
                "The database didn't answer within hooks.db_wait_seconds ({} s): {what}",
                limit.as_secs()
            ))
        };
        // (every call after this one fails, whatever the wait below finds)
        self.state.lock().expect("state lock").failed = Some(error(UNCONFIRMED));
        // (a hook's transaction only: the statement may still be running)
        self.tx.kill();
        self.settled(limit).await
    }

    /// Waits for the transaction a timeout ended to be over, and returns the error that says
    /// what is known (the same for every call that asks).
    async fn settled(&self, limit: std::time::Duration) -> ApiError {
        let error = |what: &str| {
            bad(format!(
                "The database didn't answer within hooks.db_wait_seconds ({} s): {what}",
                limit.as_secs()
            ))
        };
        // (not before the server was told to end the session and the connection is out of the
        // pool: a callback that catches the error can't go on while the statement still runs)
        // (every step of the task answers to the kill, and the longest, ending the session and
        // seeing it gone, stops at 2 s, so 5 s is above what it can take; past it the task is
        // left to end)
        let ended = self.tx.ended(std::time::Duration::from_secs(5)).await;
        if !ended {
            tracing::warn!("a transaction ended by a timeout hasn't released its connection yet");
        }
        // (read once the task is done: a commit that was sent may have gone through)
        let committing = self.tx.commit_sent();
        if committing {
            self.state.lock().expect("state lock").commit_unknown = true;
        }
        let err = if committing {
            error(
                "the transaction was being committed, and whether it was committed is not \
                 known.",
            )
        } else if ended && self.tx.rollback_confirmed() {
            error("the transaction was rolled back.")
        } else {
            error(UNCONFIRMED)
        };
        self.state.lock().expect("state lock").failed = Some(err.clone());
        err
    }

    /// The registry generation the transaction's collections started from.
    fn base_generation(&self) -> u64 {
        self.state.lock().expect("state lock").base_generation
    }

    /// The collections as a call of the transaction left them.
    fn collections_saved(&self, registry: Arc<Registry>) {
        self.state.lock().expect("state lock").registry = registry;
    }
}

/// The native calls that run in the migration's transaction (`None` for the others).
pub(super) fn call_in_tx(
    ctx: &TxContext,
    handle: &tokio::runtime::Handle,
    name: &str,
    a: &Args,
) -> Option<Result<Value, ApiError>> {
    Some(match name {
        "collection" => ctx.collection(&a.str(0)).map(|c| collection_json(&c)),
        "collections" => Ok(Value::Array(
            ctx.registry()
                .all()
                .iter()
                .map(|c| collection_json(c))
                .collect(),
        )),
        "findRecordById" => (|| {
            let c = ctx.collection(&a.str(0))?;
            let id = a.str(1);
            ctx.run(handle, move |tx, _| {
                Box::pin(async move {
                    Ok(service::find_by_id_in(tx, &c, &id)
                        .await?
                        .map(Value::Object)
                        .unwrap_or(Value::Null))
                })
            })
        })(),
        "findRecordsByFilter" => (|| {
            let c = ctx.collection(&a.str(0))?;
            let registry = ctx.registry();
            let (filter, sort, limit, offset, params) =
                (a.str(1), a.str(2), a.int(3), a.int(4), a.object(5));
            ctx.run(handle, move |tx, _| {
                Box::pin(async move {
                    let records = service::find_by_filter_in(
                        service::FilterOf::Code,
                        tx,
                        registry,
                        &c,
                        &filter,
                        &sort,
                        limit,
                        offset,
                        &params,
                    )
                    .await?;
                    Ok(Value::Array(
                        records.into_iter().map(Value::Object).collect(),
                    ))
                })
            })
        })(),
        "countRecords" => (|| {
            let c = ctx.collection(&a.str(0))?;
            let registry = ctx.registry();
            let (filter, params) = (a.str(1), a.object(2));
            ctx.run(handle, move |tx, _| {
                Box::pin(async move {
                    Ok(json!(
                        service::count_in(
                            service::FilterOf::Code,
                            tx,
                            registry,
                            &c,
                            &filter,
                            &params
                        )
                        .await?
                    ))
                })
            })
        })(),
        "save" => (|| {
            let c = ctx.collection(&a.str(0))?;
            let registry = ctx.registry();
            let mut data = a.object(1);
            let uploads = take_files(&mut data)?;
            let core = ctx.core.clone();
            ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    let saved =
                        service::save_in(&core, &registry, tx, &c, data, uploads, effects).await?;
                    Ok(Value::Object(saved))
                })
            })
        })(),
        "delete" => (|| {
            let c = ctx.collection(&a.str(0))?;
            let registry = ctx.registry();
            let id = a.str(1);
            let core = ctx.core.clone();
            ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    service::delete_in_tx(&core, &registry, tx, &c, &id, effects).await?;
                    Ok(Value::Null)
                })
            })
        })(),
        "dbQuery" => (|| {
            let (sql, params, mode) = (a.str(0), a.object(1), a.str(2));
            let records = match a.str(3) {
                name if name.is_empty() => None,
                name => Some(ctx.collection(&name)?),
            };
            // (statements that end or split the transaction the call runs in would leave the
            // wrapper rolling back what is committed)
            if let Some(word) = transaction_control(&sql) {
                return Err(bad(format!(
                    "{word} can't be run inside $app.runInTransaction or a migration: the \
                     transaction is the call's own, and ends with it."
                )));
            }
            let truncates = sql.to_ascii_lowercase().contains("truncate");
            ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    let result =
                        super::native::db_query_in(tx, &sql, &params, &mode, records.as_deref())
                            .await?;
                    effects.wrote_unattributed();
                    if truncates {
                        effects.changed_unreported();
                    }
                    Ok(result)
                })
            })
        })(),
        "settings" => serde_json::to_value(ctx.settings()).map_err(internal),
        "saveSettings" => (|| {
            let body = a.object(0);
            let core = ctx.core.clone();
            // (rules may name collections saved earlier in the transaction)
            let registry = ctx.registry();
            let replay = ctx.replay;
            let settings = ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    let (settings, before) =
                        crate::settings::patch_in(&core, tx, &registry, body, replay).await?;
                    // (published as after a change made through the API, against the settings
                    // as the transaction's first save read them)
                    effects.saved_settings(settings.clone(), before);
                    Ok(settings)
                })
            })?;
            let value = serde_json::to_value(&settings).map_err(internal)?;
            ctx.state.lock().expect("state lock").settings = Some(settings);
            Ok(value)
        })(),
        // a backup waits until no collection change is under way, and a restore replaces
        // them all: once this transaction changed one, either would wait for it for ever
        "createBackup" | "restoreBackup" => {
            if !ctx.state.lock().expect("state lock").schema_locked {
                return None;
            }
            Err(bad(
                "A backup can't be made or restored in a transaction that changed collections.",
            ))
        }
        "saveCollection" | "importCollections" => (|| {
            let (items, delete_missing) = if name == "saveCollection" {
                (vec![a.value(0)], false)
            } else {
                match a.value(0) {
                    Value::Array(items) => (items, a.value(1).as_bool().unwrap_or(false)),
                    _ => return Err(bad("importCollections expects a list of collections.")),
                }
            };
            ctx.schema_unchanged(handle)?;
            let registry = ctx.registry();
            let single = name == "saveCollection";
            let key = ctx.core.secrets_key_owned();
            let generation = ctx.base_generation();
            let replay = ctx.replay;
            let (saved, registry) = ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    // (it may build an index on, or rewrite, a large table)
                    let bound = crate::db::lift_statement_timeout(tx)
                        .await
                        .map_err(db_error)?;
                    let imported = crate::collections::tx::import(
                        tx,
                        &registry,
                        items,
                        delete_missing,
                        single,
                        key.as_deref(),
                        None,
                        replay,
                    )
                    .await?;
                    crate::db::restore_statement_timeout(tx, &bound)
                        .await
                        .map_err(db_error)?;
                    let saved = imported.saved.first().map(|c| collection_json(c));
                    let registry = Arc::new(imported.registry);
                    effects.changed_collections(
                        generation,
                        registry.clone(),
                        imported.deleted,
                        imported.removed_files,
                    );
                    Ok((saved, registry))
                })
            })?;
            ctx.collections_saved(registry);
            Ok(saved.unwrap_or(Value::Null))
        })(),
        "deleteCollection" => (|| {
            ctx.schema_unchanged(handle)?;
            let registry = ctx.registry();
            let id = a.str(0);
            let key = ctx.core.secrets_key_owned();
            let generation = ctx.base_generation();
            let registry = ctx.run(handle, move |tx, effects| {
                Box::pin(async move {
                    let bound = crate::db::lift_statement_timeout(tx)
                        .await
                        .map_err(db_error)?;
                    let (registry, deleted) =
                        crate::collections::tx::delete(tx, &registry, &id, key.as_deref()).await?;
                    crate::db::restore_statement_timeout(tx, &bound)
                        .await
                        .map_err(db_error)?;
                    let registry = Arc::new(registry);
                    effects.changed_collections(
                        generation,
                        registry.clone(),
                        vec![deleted],
                        Vec::new(),
                    );
                    Ok(registry)
                })
            })?;
            ctx.collections_saved(registry);
            Ok(Value::Null)
        })(),
        _ => return None,
    })
}

// ------------------------------------------------------------------ files and history

/// The migration files of `dir` (`*.js`, by name), with their sources. A missing
/// directory has none.
pub fn files(dir: &Path) -> Result<Vec<(String, String)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".js") || name.ends_with(".d.ts") || !entry.path().is_file() {
            continue;
        }
        let source = std::fs::read_to_string(entry.path())
            .with_context(|| format!("failed to read {}", entry.path().display()))?;
        files.push((name, source));
    }
    files.sort();
    Ok(files)
}

/// The applied migrations, oldest first.
pub async fn applied(core: &Core) -> Result<Vec<String>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    Ok(client
        .query(
            "SELECT file FROM _slonbase.app_migrations ORDER BY applied, file",
            &[],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

/// Forgets applied migrations whose files are gone, and returns them.
pub async fn sync_history(core: &Core, dir: &Path) -> Result<Vec<String>> {
    let present: Vec<String> = files(dir)?.into_iter().map(|(name, _)| name).collect();
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    Ok(client
        .query(
            "DELETE FROM _slonbase.app_migrations WHERE NOT (file = ANY($1)) RETURNING file",
            &[&present],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

// ------------------------------------------------------------------ running

/// Applies the pending migrations of `dir`, in order, and returns them. `hooks_dir` is
/// where `require()` finds modules.
pub async fn up(core: &Arc<Core>, dir: &Path, hooks_dir: &Path) -> Result<Vec<String>> {
    let pending: Vec<(String, String)> = {
        let files = files(dir)?;
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let done = applied(core).await?;
        files
            .into_iter()
            .filter(|(name, _)| !done.contains(name))
            .collect()
    };
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let runtime = MigrationRuntime::start(core, hooks_dir)?;
    let mut ran = Vec::new();
    for (name, source) in pending {
        if run_one(core, &runtime, &name, &source, Direction::Up).await? {
            tracing::info!(migration = %name, "applied migration");
            ran.push(name);
        }
    }
    Ok(ran)
}

/// Reverts the last `count` applied migrations (newest first) and returns them.
pub async fn down(
    core: &Arc<Core>,
    dir: &Path,
    hooks_dir: &Path,
    count: usize,
) -> Result<Vec<String>> {
    let files = files(dir)?;
    let mut done = applied(core).await?;
    done.reverse();
    done.truncate(count);
    if done.is_empty() {
        return Ok(Vec::new());
    }
    let runtime = MigrationRuntime::start(core, hooks_dir)?;
    let mut reverted = Vec::new();
    for name in done {
        let Some((_, source)) = files.iter().find(|(n, _)| *n == name) else {
            bail!(
                "the applied migration {name:?} isn't in {}; restore the file, or remove it \
                 from the history with `slonbase migrate history-sync`",
                dir.display()
            );
        };
        if run_one(core, &runtime, &name, source, Direction::Down).await? {
            tracing::info!(migration = %name, "reverted migration");
            reverted.push(name);
        }
    }
    Ok(reverted)
}

/// Runs one migration in its own transaction. Returns false when another instance already
/// applied (or reverted) it.
async fn run_one(
    core: &Arc<Core>,
    runtime: &MigrationRuntime,
    name: &str,
    source: &str,
    direction: Direction,
) -> Result<bool> {
    // (before the collections are read: a registry installed meanwhile is a newer one)
    let generation = core.registry_generation();
    let (tx, effects, worker) = TxHandle::start(core);
    let file = name.to_string();
    let key = core.secrets_key_owned();
    let started = tx
        .run(move |tx, _| {
            Box::pin(async move {
                // a migration may build an index on, or rewrite, a large table
                tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT)
                    .await
                    .map_err(db_error)?;
                tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATIONS_LOCK_KEY])
                    .await
                    .map_err(db_error)?;
                let applied = tx
                    .query_opt(
                        "SELECT 1 FROM _slonbase.app_migrations WHERE file = $1",
                        &[&file],
                    )
                    .await
                    .map_err(db_error)?
                    .is_some();
                let registry = store::load_with(tx, key.as_deref())
                    .await
                    .map_err(ApiError::internal)?;
                Ok((applied, registry))
            })
        })
        .await;
    let (applied, registry) = match started {
        Ok(started) => started,
        Err(err) => {
            drop(tx);
            let _ = worker.await;
            bail!("migration {name}: {}", err.message);
        }
    };
    if applied == (direction == Direction::Up) {
        drop(tx);
        let _ = worker.await;
        return Ok(false);
    }

    let mut ctx = TxContext::new(core, tx.clone(), generation, Arc::new(registry), None);
    ctx.replay = true;
    let outcome = match runtime.run(name, source, direction, ctx.clone()).await {
        Ok(()) => {
            let file = name.to_string();
            let recorded = tx
                .run(move |tx, _| {
                    Box::pin(async move {
                        let sql = match direction {
                            Direction::Up => {
                                "INSERT INTO _slonbase.app_migrations (file) VALUES ($1)"
                            }
                            Direction::Down => {
                                "DELETE FROM _slonbase.app_migrations WHERE file = $1"
                            }
                        };
                        // (the history's trouble, not the migration's)
                        tx.execute(sql, &[&file]).await.map_err(|e| {
                            let status = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
                            ApiError::new(status, db_error(e).message)
                        })?;
                        Ok(())
                    })
                })
                .await;
            match recorded {
                Ok(()) => tx.commit().await,
                Err(err) => Err(err),
            }
        }
        Err(message) => Err(ApiError::bad_request(message)),
    };
    drop(tx);
    conclude(core, &ctx, effects, worker, outcome)
        .await
        .map_err(|err| {
            let failed = format!("migration {name} failed: {}", err.message);
            if err.status.is_client_error() {
                anyhow::Error::new(crate::error::MigrationFailed(failed))
            } else {
                anyhow::anyhow!(failed)
            }
        })?;
    Ok(true)
}

/// How long [`conclude`] waits for the task of a transaction that was killed to end.
const KILLED_TASK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Ends a transaction whose handles are gone: waits for its task, and acts on its ledger for
/// `outcome` (the collections and settings it changed are published when it is a success).
async fn conclude(
    core: &Arc<Core>,
    ctx: &TxContext,
    effects: Arc<tokio::sync::Mutex<Ledger>>,
    worker: tokio::task::JoinHandle<()>,
    outcome: Result<(), ApiError>,
) -> Result<(), ApiError> {
    let mut worker = worker;
    let mut killed = false;
    if outcome.is_err() {
        if ctx.state.lock().expect("state lock").failed.is_some() {
            // (ended by a timeout: a statement, or the commit, may be running, and the connection
            // goes with it)
            ctx.tx.kill();
            killed = true;
        } else {
            worker.abort();
        }
    }
    if killed {
        // (the task answers to the kill at every step, and ending the session takes 2 s at
        // most: a wait past that is not for the database to end)
        if tokio::time::timeout(KILLED_TASK_WAIT, &mut worker)
            .await
            .is_err()
        {
            tracing::warn!("a transaction ended by a timeout didn't end; its connection is closed");
            worker.abort();
            let _ = worker.await;
        }
    } else {
        let _ = worker.await;
    }
    // (COMMIT was sent and the connection failed, or the transaction was killed while it waited:
    // the rows may be committed)
    if ctx.tx.commit_watch().lost() {
        ctx.state.lock().expect("state lock").commit_unknown = true;
    }
    let mut effects = std::mem::take(&mut *effects.lock().await);
    // (what the model hooks of a call kept, when the call didn't get to hand it over)
    effects.append(std::mem::take(&mut *kept_files(&ctx.kept)));
    if ctx.state.lock().expect("state lock").commit_unknown {
        effects.apply_unknown(core).await;
        return outcome;
    }
    effects.apply(core, outcome).await
}

/// The transaction of a `$app.runInTransaction` call in a hook, until it ends.
struct HookTx {
    /// The place among the few that hooks' transactions may take (see `Core::hook_transactions`).
    permit: tokio::sync::OwnedSemaphorePermit,
    ctx: TxContext,
    effects: Arc<tokio::sync::Mutex<Ledger>>,
    worker: tokio::task::JoinHandle<()>,
}

thread_local! {
    static HOOK_TX: RefCell<Option<HookTx>> = const { RefCell::new(None) };
}

/// Starts the transaction of `$app.runInTransaction` in a hook: the database calls of this
/// thread run in it until [`end_hook_tx`]. Returns true, starting nothing, where one is
/// already open (a migration's, or an outer `runInTransaction`'s): the call joins it.
pub(super) fn begin_hook_tx(shared: &Shared, core: &Arc<Core>) -> Result<bool, ApiError> {
    let handle = &shared.handle;
    if current().is_some() {
        return Ok(true);
    }
    if core.hook_transaction_slots == 0 {
        return Err(bad(
            "$app.runInTransaction needs a database pool of at least two connections for the \
             API (database.max_connections, or projects.max_connections in a project).",
        ));
    }
    // a transaction holds a connection until its function returns: only so many at once, so
    // that they don't take the whole pool (the wait is bounded like the handler is)
    let permit = handle
        .block_on(async {
            tokio::time::timeout(
                shared.tx_wait,
                core.hook_transactions.clone().acquire_owned(),
            )
            .await
        })
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| {
            bad(format!(
                "Too many $app.runInTransaction calls are running ({} at most at once, half the \
                 database pool): none was free within {} s.",
                core.hook_transaction_slots,
                shared.tx_wait.as_secs()
            ))
        })?;
    let generation = core.registry_generation();
    let registry = core.registry();
    // (inside the runtime, which the transaction's task is spawned on)
    let (tx, effects, worker) = handle.block_on(async { TxHandle::start_killable(core) });
    let ctx = TxContext::new(core, tx, generation, registry, shared.db_wait);
    CURRENT.with(|c| *c.borrow_mut() = Some(ctx.clone()));
    HOOK_TX.with(|h| {
        *h.borrow_mut() = Some(HookTx {
            permit,
            ctx,
            effects,
            worker,
        })
    });
    Ok(false)
}

/// Ends the transaction of [`begin_hook_tx`]: commits it, or rolls it back.
pub(super) fn end_hook_tx(
    core: &Arc<Core>,
    handle: &tokio::runtime::Handle,
    commit: bool,
) -> Result<(), ApiError> {
    let Some(HookTx {
        permit,
        ctx,
        effects,
        worker,
    }) = HOOK_TX.with(|h| h.borrow_mut().take())
    else {
        return Ok(());
    };
    CURRENT.with(|c| c.borrow_mut().take());
    handle.block_on(async {
        let failed = ctx.state.lock().expect("state lock").failed.clone();
        let outcome = if let Some(err) = failed {
            Err(err)
        } else if commit {
            // (within `hooks.db_wait_seconds` too: a callback with no database call of its own
            // reaches the commit while the transaction may still wait for a connection)
            match ctx.db_wait {
                None => ctx.tx.commit().await,
                Some(limit) => match tokio::time::timeout(limit, ctx.tx.commit()).await {
                    Ok(done) => done,
                    Err(_) => Err(ctx.end_after_timeout(limit).await),
                },
            }
        } else {
            Err(ApiError::bad_request("the transaction was rolled back"))
        };
        let result = conclude(core, &ctx, effects, worker, outcome).await;
        // (the connection is back in the pool by now: the slot is free again)
        drop(permit);
        // (a rollback that was asked for is not a failure)
        if commit { result } else { Ok(()) }
    })
}

/// Rolls back a hook's transaction that its handler left open (it was stopped midway).
pub(super) fn abandon_hook_tx(shared: &Arc<Shared>) {
    if HOOK_TX.with(|h| h.borrow().is_none()) {
        return;
    }
    if let Ok(core) = shared.core() {
        let _ = end_hook_tx(&core, &shared.handle, false);
    }
}

struct Job {
    name: String,
    source: String,
    direction: Direction,
    ctx: TxContext,
    reply: tokio::sync::oneshot::Sender<Result<(), String>>,
}

/// A JavaScript runtime on a thread of its own, running migration files one at a time.
struct MigrationRuntime {
    jobs: std::sync::mpsc::Sender<Job>,
}

impl MigrationRuntime {
    fn start(core: &Arc<Core>, hooks_dir: &Path) -> Result<Self> {
        let shared = Arc::new(Shared {
            store: Default::default(),
            handle: tokio::runtime::Handle::current(),
            core: RwLock::new(Arc::downgrade(core)),
            dir: crate::fsutil::canonicalize(hooks_dir).unwrap_or_else(|_| hooks_dir.to_path_buf()),
            db_wait: None,
            tx_wait: std::time::Duration::from_secs(30),
            files_dir: None,
            modules: None,
            // (migration files are the operator's, run once on deploy: not guarded)
            http_guard: super::native::HttpGuard {
                enabled: false,
                allow_hosts: Vec::new(),
            },
        });
        let (jobs, receiver) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("slonbase-migrations".into())
            .stack_size(super::THREAD_STACK)
            .spawn(move || {
                let started = new_runtime(&shared);
                for job in receiver {
                    let result = match &started {
                        Ok((_rt, ctx)) => run_file(ctx, &job),
                        Err(err) => Err(err.clone()),
                    };
                    let _ = job.reply.send(result);
                }
            })?;
        Ok(Self { jobs })
    }

    async fn run(
        &self,
        name: &str,
        source: &str,
        direction: Direction,
        ctx: TxContext,
    ) -> Result<(), String> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Job {
                name: name.to_string(),
                source: source.to_string(),
                direction,
                ctx,
                reply,
            })
            .map_err(|_| "the migrations runtime stopped".to_string())?;
        result
            .await
            .map_err(|_| "the migrations runtime stopped".to_string())?
    }
}

/// A runtime with the prelude (and no hooks).
fn new_runtime(shared: &Arc<Shared>) -> Result<(Runtime, Context), String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(super::STACK_LIMIT);
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    ctx.with(|ctx| -> Result<(), String> {
        let globals = ctx.globals();
        let js = |e: rquickjs::Error| e.to_string();
        let call_shared = shared.clone();
        globals
            .set(
                "__native_call",
                Function::new(ctx.clone(), move |name: String, args: String| {
                    super::native::call(&call_shared, &name, &args)
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        globals
            .set(
                "__native_next",
                Function::new(ctx.clone(), |_state: String| -> String {
                    super::envelope(Err(ApiError::bad_request(
                        "e.next() isn't available in migrations.",
                    )))
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        globals
            .set(
                "__native_log",
                Function::new(ctx.clone(), |level: String, message: String| {
                    match level.as_str() {
                        "error" => tracing::error!(target: "slonbase::js", "{message}"),
                        "warn" => tracing::warn!(target: "slonbase::js", "{message}"),
                        "debug" => tracing::debug!(target: "slonbase::js", "{message}"),
                        _ => tracing::info!(target: "slonbase::js", "{message}"),
                    }
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        globals
            .set("__hooks", shared.dir.to_string_lossy().to_string())
            .map_err(js)?;
        ctx.eval::<(), _>(PRELUDE)
            .catch(&ctx)
            .map_err(|e| format!("prelude: {e}"))?;
        Ok(())
    })?;
    Ok((rt, ctx))
}

/// Evaluates a migration file and runs its up or down function, with the native calls
/// routed to the migration's transaction.
fn run_file(ctx: &Context, job: &Job) -> Result<(), String> {
    CURRENT.with(|c| *c.borrow_mut() = Some(job.ctx.clone()));
    let result = ctx.with(|ctx| -> Result<(), String> {
        let mut options = rquickjs::context::EvalOptions::default();
        options.global = true;
        options.strict = false;
        options.filename = Some(job.name.clone());
        ctx.eval_with_options::<(), _>(job.source.as_str(), options)
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        let run: Function = ctx
            .globals()
            .get("__runMigration")
            .map_err(|e| e.to_string())?;
        let direction = match job.direction {
            Direction::Up => "up",
            Direction::Down => "down",
        };
        let out: String = run
            .call((direction,))
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        let out: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        match out.get("err") {
            Some(Value::String(message)) => Err(message.clone()),
            Some(other) => Err(other.to_string()),
            None => Ok(()),
        }
    });
    // promises the migration created (draining stops at the first job that throws)
    let _ = ctx.with(|ctx| ctx.drain_jobs());
    CURRENT.with(|c| c.borrow_mut().take());
    super::native::set_uploads(Vec::new());
    result
}

// ------------------------------------------------------------------ writing files

/// A file name for a new migration: `<unix seconds>_<name>.js`, later than every file
/// already in `dir`.
pub fn new_file_name(dir: &Path, name: &str) -> PathBuf {
    let slug: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let slug = slug.trim_matches('_');
    let mut stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // keep the order when several files are written within a second
    if let Ok(existing) = files(dir) {
        for (file, _) in existing {
            if let Some(n) = file.split('_').next().and_then(|n| n.parse::<u64>().ok()) {
                stamp = stamp.max(n + 1);
            }
        }
    }
    dir.join(format!("{stamp}_{slug}.js"))
}

/// Writes a migration file and returns its path.
pub fn write(dir: &Path, name: &str, up: &str, down: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let path = new_file_name(dir, name);
    let body = format!(
        "/// <reference path=\"../slonbase_data/types.d.ts\" />\nmigrate((app) => {{\n{up}\n}}, (app) => {{\n{down}\n}})\n"
    );
    std::fs::write(&path, body).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("serializes")
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A blank migration (`slonbase migrate create <name>`).
pub fn write_blank(dir: &Path, name: &str) -> Result<PathBuf> {
    write(
        dir,
        name,
        "  // add up queries...",
        "  // add down queries...",
    )
}

/// A migration that imports every collection as it is now (`slonbase migrate collections`).
pub fn write_snapshot(dir: &Path, registry: &Registry) -> Result<PathBuf> {
    let snapshot: Vec<Value> = registry
        .all()
        .iter()
        .filter(|c| !c.system)
        .map(|c| collection_json(c))
        .collect();
    let up = format!(
        "  const snapshot = {};\n\n  return app.importCollections(snapshot, false);",
        indent(&pretty(&Value::Array(snapshot))).trim_start()
    );
    write(dir, "collections_snapshot", &up, "  return null;")
}

/// What a collection change was, for [`write_change`].
pub enum Change<'a> {
    Created(&'a Collection),
    Updated {
        old: &'a Collection,
        new: &'a Collection,
    },
    Deleted(&'a Collection),
}

/// A migration that redoes (and undoes) a collection change made in the dashboard or with
/// the collections API (automigrate).
pub fn write_change(dir: &Path, change: Change<'_>) -> Result<PathBuf> {
    let definition = |c: &Collection| indent(&pretty(&collection_json(c)));
    let id = |c: &Collection| serde_json::to_string(&c.id).expect("serializes");
    match change {
        Change::Created(c) => write(
            dir,
            &format!("created_{}", c.name),
            &format!(
                "  const collection = new Collection({});\n\n  return app.save(collection);",
                definition(c).trim_start()
            ),
            &format!(
                "  const collection = app.findCollectionByNameOrId({});\n\n  return app.delete(collection);",
                id(c)
            ),
        ),
        Change::Updated { old, new } => write(
            dir,
            &format!("updated_{}", new.name),
            &format!(
                "  const collection = app.findCollectionByNameOrId({});\n\n  unmarshal({}, collection);\n\n  return app.save(collection);",
                id(new),
                definition(new).trim_start()
            ),
            &format!(
                "  const collection = app.findCollectionByNameOrId({});\n\n  unmarshal({}, collection);\n\n  return app.save(collection);",
                id(old),
                definition(old).trim_start()
            ),
        ),
        Change::Deleted(c) => write(
            dir,
            &format!("deleted_{}", c.name),
            &format!(
                "  const collection = app.findCollectionByNameOrId({});\n\n  return app.delete(collection);",
                id(c)
            ),
            &format!(
                "  const collection = new Collection({});\n\n  return app.save(collection);",
                definition(c).trim_start()
            ),
        ),
    }
}

/// Writes the automigrate files for collection changes, when automigrate is on, and marks
/// them applied (the changes already are). Failures are logged: the change happened.
pub async fn automigrate(core: &Core, changes: Vec<Change<'_>>) {
    let Some(dir) = core.automigrate_dir() else {
        return;
    };
    let mut written = Vec::new();
    for change in changes {
        match write_change(dir, change) {
            Ok(path) => {
                tracing::info!(file = %path.display(), "wrote migration");
                if let Some(name) = path.file_name() {
                    written.push(name.to_string_lossy().to_string());
                }
            }
            Err(err) => tracing::error!(error = %format!("{err:#}"), "failed to write a migration"),
        }
    }
    if written.is_empty() {
        return;
    }
    let recorded = async {
        let client = core
            .db()
            .get()
            .await
            .map_err(crate::db::describe_pool_error)?;
        client
            .execute(
                "INSERT INTO _slonbase.app_migrations (file) SELECT unnest($1::text[]) ON CONFLICT DO NOTHING",
                &[&written],
            )
            .await?;
        anyhow::Ok(())
    };
    if let Err(err) = recorded.await {
        tracing::error!(error = %format!("{err:#}"), "failed to mark the written migrations applied");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_that_end_the_transaction_are_found_past_space_and_comments() {
        for (sql, word) in [
            ("COMMIT", "COMMIT"),
            ("  commit;", "COMMIT"),
            ("/* a /* nested */ b */ End", "END"),
            ("-- x\n\n  Begin", "BEGIN"),
            ("start transaction", "START"),
            ("abort", "ABORT"),
            ("RELEASE SAVEPOINT a", "RELEASE"),
            ("prepare  transaction 'x'", "PREPARE TRANSACTION"),
            ("PREPARE /*x*/ TRANSACTION 'x'", "PREPARE TRANSACTION"),
            ("PREPARE -- c\nTRANSACTION 'x'", "PREPARE TRANSACTION"),
            ("-- c\rCOMMIT", "COMMIT"),
            (";COMMIT", "COMMIT"),
            ("; /* x */ ; commit", "COMMIT"),
        ] {
            assert_eq!(transaction_control(sql).as_deref(), Some(word), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "-- commit\nSELECT 1",
            "/* commit */ SELECT 'commit'",
            "PREPARE stmt AS SELECT 1",
            "UPDATE t SET committed = 1",
            "",
        ] {
            assert_eq!(transaction_control(sql), None, "{sql}");
        }
    }

    /// What a nested call recorded is handed over when its future is dropped, also while another
    /// call holds what was kept (the lock is never held across an await, so it is let go soon).
    #[test]
    fn a_stopped_call_hands_over_what_it_recorded_while_the_kept_effects_are_held() {
        let kept = Arc::new(std::sync::Mutex::new(Ledger::default()));
        let mut own = Ledger::default();
        own.delete_record_for_tests("c", "r");
        let holder = {
            let kept = kept.clone();
            let (held, ready) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let _guard = kept.lock().unwrap();
                held.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
            });
            ready.recv().unwrap();
            thread
        };
        drop(KeepOnDrop {
            effects: &mut own,
            kept: kept.clone(),
            nested: true,
            done: false,
        });
        holder.join().unwrap();
        assert_eq!(kept.lock().unwrap().deleted_records_for_tests(), 1);
        assert_eq!(own.deleted_records_for_tests(), 0);
    }
}
