//! Collection metadata (`_slonbase.collections`) and the in-memory registry.
//!
//! Every change runs the table DDL and the metadata write in one transaction, under the
//! schema advisory lock, so a failed change leaves both untouched.

use std::sync::Arc;

use anyhow::{Context, Result};
use deadpool_postgres::{GenericClient, Pool};
use tokio_postgres::error::SqlState;

use super::model::{Collection, FieldKind, RuleAction};
use super::schema;
use crate::datetime;
use crate::db::describe_pool_error;
use crate::migrations::SCHEMA_LOCK_KEY;
use crate::secrets::SecretsKey;

/// A snapshot of all collections, ordered by creation.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    items: Vec<Arc<Collection>>,
    /// What [`FINGERPRINT`] gave when these were read; none for a registry put together here.
    fingerprint: Option<String>,
}

impl Registry {
    pub fn new(items: Vec<Collection>) -> Self {
        Self {
            items: items.into_iter().map(Arc::new).collect(),
            fingerprint: None,
        }
    }

    /// Whether the stored collections are still the ones this was read from.
    pub(crate) fn matches(&self, fingerprint: Option<&str>) -> bool {
        self.fingerprint.as_deref() == fingerprint
    }

    pub fn all(&self) -> &[Arc<Collection>] {
        &self.items
    }

    pub fn by_id(&self, id: &str) -> Option<&Arc<Collection>> {
        self.items.iter().find(|c| c.id == id)
    }

    /// Finds a collection by id or (case-insensitive) name.
    pub fn get(&self, id_or_name: &str) -> Option<&Arc<Collection>> {
        self.by_id(id_or_name).or_else(|| {
            self.items
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(id_or_name))
        })
    }

    /// Relation fields (collection, field name) that point to `collection_id`.
    pub fn references_to(&self, collection_id: &str) -> Vec<(Arc<Collection>, String)> {
        let mut refs = Vec::new();
        for c in &self.items {
            for f in &c.fields {
                if let FieldKind::Relation(o) = &f.kind {
                    if o.collection_id == collection_id {
                        refs.push((c.clone(), f.name.clone()));
                    }
                }
            }
        }
        refs
    }
}

/// Changes with every collection added, changed or removed (a row's `xmin` is the
/// transaction that wrote it). Over `_slonbase.collections`.
pub(crate) const FINGERPRINT: &str = "encode(sha256(convert_to(string_agg(id || ':' || xmin::text, ',' ORDER BY id), 'UTF8')), 'hex')";

/// Loads every collection, decrypting their OAuth2 client secrets with `key` (see
/// [`crate::secrets`]).
pub async fn load_with(client: &impl GenericClient, key: Option<&SecretsKey>) -> Result<Registry> {
    let rows = client
        .query(
            &format!(
                "SELECT data, {}, {}, id, (SELECT {FINGERPRINT} FROM _slonbase.collections)
                 FROM _slonbase.collections ORDER BY created, id",
                datetime::sql_format("created"),
                datetime::sql_format("updated")
            ),
            &[],
        )
        .await?;

    let fingerprint = rows.first().and_then(|row| row.get(4));
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let mut data: serde_json::Value = row.get(0);
        let id: String = row.get(3);
        crate::secrets::open_collection(&mut data, key, &id)?;
        let mut c: Collection =
            serde_json::from_value(data).context("invalid stored collection")?;
        c.created = row.get(1);
        c.updated = row.get(2);
        if c.is_superusers() {
            // (rules an earlier version let be set: superusers only, as they were meant to be)
            for rule in [
                &mut c.list_rule,
                &mut c.view_rule,
                &mut c.create_rule,
                &mut c.update_rule,
                &mut c.delete_rule,
            ] {
                *rule = None;
            }
            if let Some(auth) = c.auth.as_mut() {
                auth.manage_rule = None;
            }
        }
        if c.id == super::system::EXTERNAL_AUTHS_COLLECTION_ID {
            c.create_rule = None;
            c.update_rule = None;
        }
        items.push(c);
    }
    Ok(Registry {
        fingerprint,
        ..Registry::new(items)
    })
}

pub async fn load_from_pool_with(pool: &Pool, key: Option<&SecretsKey>) -> Result<Registry> {
    let client = pool.get().await.map_err(describe_pool_error)?;
    load_with(&client, key).await
}

/// The stored form of a collection, its OAuth2 client secrets encrypted with `key`.
fn stored_json(c: &Collection, key: Option<&SecretsKey>) -> serde_json::Value {
    let mut value = serde_json::to_value(c).expect("collection serializes");
    crate::secrets::seal_collection(&mut value, key, &c.id);
    if let Some(obj) = value.as_object_mut() {
        // kept in their own columns
        obj.remove("created");
        obj.remove("updated");
    }
    value
}

#[derive(Debug)]
pub enum WriteError {
    /// A database constraint rejected the change (e.g. a duplicate name from another instance).
    Conflict(String),
    /// Another instance changed (or deleted) a collection after the change was checked against
    /// it. The change is not applied, and may be sent again.
    Changed(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for WriteError {
    fn from(e: anyhow::Error) -> Self {
        WriteError::Other(e)
    }
}

impl From<tokio_postgres::Error> for WriteError {
    fn from(e: tokio_postgres::Error) -> Self {
        if let Some(db) = e.as_db_error() {
            use tokio_postgres::error::SqlState;
            let code = db.code();
            if *code == SqlState::UNIQUE_VIOLATION
                || *code == SqlState::DUPLICATE_TABLE
                || *code == SqlState::DUPLICATE_OBJECT
            {
                return WriteError::Conflict(db.message().to_string());
            }
            if *code == SqlState::NOT_NULL_VIOLATION
                || *code == SqlState::INVALID_TEXT_REPRESENTATION
                || *code == SqlState::CANNOT_COERCE
                || *code == SqlState::DATATYPE_MISMATCH
                || *code == SqlState::INVALID_DATETIME_FORMAT
                || *code == SqlState::FEATURE_NOT_SUPPORTED
                // e.g. more dimensions than a vector index takes
                || *code == SqlState::PROGRAM_LIMIT_EXCEEDED
            {
                return WriteError::Conflict(db.message().to_string());
            }
            // e.g. an index method without an operator class for the column's type, or an
            // operator class of an extension the database doesn't have
            if *code == SqlState::UNDEFINED_OBJECT || *code == SqlState::WRONG_OBJECT_TYPE {
                let hint = extension_hint(db.message(), db.routine().unwrap_or_default());
                return WriteError::Conflict(format!("{}{hint}", db.message()));
            }
            // records there already break a constraint being added
            if *code == SqlState::CHECK_VIOLATION
                || *code == SqlState::EXCLUSION_VIOLATION
                || *code == SqlState::DATA_EXCEPTION
            {
                return WriteError::Conflict(db.message().to_string());
            }
            // e.g. dropping a column or table a view collection uses
            if *code == SqlState::DEPENDENT_OBJECTS_STILL_EXIST {
                let detail = db.detail().map(|d| format!(" ({d})")).unwrap_or_default();
                return WriteError::Conflict(format!(
                    "{}{detail}; change or delete the view collections that use it first",
                    db.message()
                ));
            }
        }
        WriteError::Other(e.into())
    }
}

/// What to install when an index or column needs an extension the database doesn't have.
/// Told by the names in the message and the function that raised it, as the message itself is
/// translated (`lc_messages`).
fn extension_hint(message: &str, routine: &str) -> &'static str {
    let names: Vec<&str> = message
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .collect();
    let named = |name: &str| names.contains(&name);
    // (a type that isn't there, not a missing operator class for one that is)
    let no_type = routine == "typenameType";
    let no_opclass = routine == "ResolveOpClass";
    if no_type && named("geography") {
        "; it comes with the PostGIS extension: run CREATE EXTENSION postgis in this database"
    } else if (no_type && named("vector")) || (!no_opclass && (named("hnsw") || named("ivfflat"))) {
        "; it comes with the pgvector extension: run CREATE EXTENSION vector in this database"
    } else if names.iter().any(|name| name.ends_with("_trgm_ops")) {
        "; it comes with the pg_trgm extension: run CREATE EXTENSION pg_trgm in this database"
    } else if no_opclass && named("gist") && !names.iter().any(|name| name.ends_with("_ops")) {
        "; an exclude constraint with equal fields needs the btree_gist extension: run CREATE EXTENSION btree_gist in this database"
    } else {
        ""
    }
}

/// Recreates a view collection from its query, updating its fields when the columns it
/// returns changed.
pub(super) async fn rebuild_view(
    tx: &deadpool_postgres::Transaction<'_>,
    view: &mut Collection,
    key: Option<&SecretsKey>,
) -> Result<(), WriteError> {
    tx.batch_execute(super::view::SEARCH_PATH).await?;
    let query = view.view_query.clone().unwrap_or_default();
    let fields = super::view::infer_fields(tx, &query, &view.fields)
        .await
        .map_err(|message| {
            WriteError::Conflict(format!(
                "it would break the view collection {:?} ({message}); change its query first",
                view.name
            ))
        })?;
    // the indexes of a materialized view were checked against the fields it had
    let missing = view.indexes.iter().find_map(|raw| {
        let index = super::indexes::Index::parse(raw).ok()?;
        index
            .fields()
            .find(|column| !fields.iter().any(|f| f.name == *column))
            .map(str::to_string)
    });
    if let Some(column) = missing {
        return Err(WriteError::Conflict(format!(
            "it would break an index of the view collection {:?} (it has no field {column:?}); change its indexes first",
            view.name
        )));
    }
    let changed = fields != view.fields;
    view.fields = fields;
    for statement in schema::create(view) {
        tx.batch_execute(&statement).await?;
    }
    if changed {
        tx.execute(
            "UPDATE _slonbase.collections SET data = $2, updated = now() WHERE id = $1",
            &[&view.id, &stored_json(view, key)],
        )
        .await?;
    }
    Ok(())
}

/// Recreates view collections whose PostgreSQL view is missing (e.g. dropped by hand).
/// Problems are logged; the collection then fails on reads until its query is fixed.
pub async fn heal_views_with(pool: &Pool, key: Option<&SecretsKey>) -> Result<()> {
    let mut client = pool.get().await.map_err(describe_pool_error)?;
    let registry = load_with(&client, key).await?;
    for view in registry.all().iter().filter(|c| c.is_view()) {
        let exists: bool = client
            .query_one(
                "SELECT to_regclass($1) IS NOT NULL",
                &[&schema::table_ref(&view.name)],
            )
            .await?
            .get(0);
        if exists {
            continue;
        }
        let tx = client.transaction().await?;
        // rebuilding a view may wait for the schema lock behind a long change
        tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
            .await?;
        let mut view = view.as_ref().clone();
        match rebuild_view(&tx, &mut view, key).await {
            Ok(()) => {
                tx.commit().await?;
                tracing::warn!(collection = %view.name, "recreated a missing view");
            }
            Err(err) => {
                drop(tx);
                tracing::error!(collection = %view.name, error = ?err, "failed to recreate a missing view");
            }
        }
    }
    Ok(())
}

/// Makes the indexes, constraints and generated columns that aren't what their collection
/// defines again, and returns how many tables were repaired (see `drift`).
pub(crate) async fn repair_definitions_with(
    pool: &Pool,
    key: Option<&SecretsKey>,
) -> Result<usize> {
    super::drift::repair(pool, key).await
}

/// The collections whose realtime trigger isn't what the collection calls for (missing, with
/// other arguments or events, a condition or columns it fires for, on another function, or
/// disabled), among those with a table. (What is checked is the trigger on each collection's own
/// table; the copies PostgreSQL makes of it on the partitions of a time series are its own.)
async fn drifted_triggers(
    client: &impl GenericClient,
    registry: &Registry,
) -> Result<Vec<Arc<Collection>>> {
    // (one query for every table: its trigger's arguments, if it has one)
    let rows = client
        .query(
            "SELECT c.relname::text, t.tgargs, t.tgtype::int4, f.proname::text, fn.nspname::text,
                    t.tgenabled::text,
                    (t.tgqual IS NULL AND cardinality(t.tgattr::int2[]) = 0 AND t.tgconstraint = 0)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = $1
             LEFT JOIN pg_trigger t ON t.tgrelid = c.oid AND t.tgname = $2 AND NOT t.tgisinternal
             LEFT JOIN pg_proc f ON f.oid = t.tgfoid
             LEFT JOIN pg_namespace fn ON fn.oid = f.pronamespace
             WHERE c.relkind IN ('r', 'p')",
            &[&schema::DATA_SCHEMA, &schema::REALTIME_TRIGGER],
        )
        .await?;
    // AFTER (the default) + ROW (1) + INSERT (4) + DELETE (8) + UPDATE (16)
    const EVENTS: i32 = 1 | 4 | 8 | 16;
    let mut installed = std::collections::HashMap::new();
    for row in rows {
        let name: String = row.get(0);
        let trigger = row.get::<_, Option<Vec<u8>>>(1).map(|args| {
            // (each argument ends with a NUL: the last piece is the empty one after it)
            let mut parts: Vec<&[u8]> = args.split(|b| *b == 0).collect();
            parts.pop();
            let args: Vec<String> = parts
                .into_iter()
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect();
            let function = (
                row.get::<_, Option<String>>(3),
                row.get::<_, Option<String>>(4),
            );
            // (enabled as it is for a session of any role: 'O')
            let enabled = row.get::<_, Option<String>>(5).as_deref() == Some("O");
            // (for every row: no WHEN condition, no `UPDATE OF` columns)
            let every_row = row.get::<_, Option<bool>>(6) == Some(true);
            (
                args,
                row.get::<_, Option<i32>>(2) == Some(EVENTS) && enabled && every_row,
                function,
            )
        });
        installed.insert(name, trigger);
    }
    let mut drifted = Vec::new();
    for c in registry.all().iter().filter(|c| !c.is_view()) {
        let Some(trigger) = installed.get(&c.name) else {
            // (no table: not for this to make)
            tracing::warn!(collection = %c.name, "a collection has no table to put its realtime trigger on");
            continue;
        };
        let current = trigger.as_ref().is_some_and(|(args, events, function)| {
            *events
                && *args == schema::trigger_arguments(c)
                && function.0.as_deref() == Some("record_change")
                && function.1.as_deref() == Some("_slonbase")
        });
        if !current {
            drifted.push(c.clone());
        }
    }
    Ok(drifted)
}

/// Makes the realtime triggers of the collections' tables what the collections call for, and
/// returns how many it made again. The trigger function reads what it is given by position,
/// so after an upgrade the triggers made by the version before may pass less (or other) than
/// the function now reads; this is what makes them again, without a save of each collection.
/// It looks first without the schema lock, which is taken only to repair.
pub async fn reconcile_realtime_triggers_with(
    pool: &Pool,
    key: Option<&SecretsKey>,
) -> Result<usize> {
    let mut client = pool.get().await.map_err(describe_pool_error)?;
    let registry = load_with(&client, key).await?;
    let found = drifted_triggers(&client, &registry).await?.len();
    if found == 0 {
        return Ok(0);
    }
    tracing::info!(found, "making the realtime triggers of collections again");
    let tx = client.transaction().await?;
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    // (a long transaction on a table, or a schema change, must not hold the start for ever:
    // this fails after the time, and the next start tries again)
    tx.batch_execute("SET LOCAL lock_timeout = '30s'").await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
        .await?;
    // (again under the lock: a change of a collection, or another instance, may have been first)
    let registry = load_with(&tx, key).await?;
    let drifted = drifted_triggers(&tx, &registry).await?;
    for c in &drifted {
        // (dropped first: PostgreSQL won't replace a constraint trigger of that name, and a
        // trigger of ours is made again whole either way; the transaction keeps the table
        // covered, since the drop is undone with it if anything fails)
        tx.batch_execute(&format!(
            "DROP TRIGGER IF EXISTS {} ON {}",
            schema::REALTIME_TRIGGER,
            schema::table_ref(&c.name)
        ))
        .await?;
        tx.batch_execute(&schema::realtime_trigger(c)).await?;
    }
    tx.commit().await?;
    if !drifted.is_empty() {
        tracing::info!(
            repaired = drifted.len(),
            "made the realtime triggers of collections again"
        );
    }
    Ok(drifted.len())
}

/// Stores a new collection's definition (its table must be created in the same transaction).
pub async fn insert_metadata_with(
    client: &impl GenericClient,
    c: &Collection,
    key: Option<&SecretsKey>,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO _slonbase.collections (id, name, data) VALUES ($1, $2, $3)",
            &[&c.id, &c.name, &stored_json(c, key)],
        )
        .await?;
    Ok(())
}

/// Refuses a rule with a `jsonPath()` PostgreSQL can't read, which would fail every request
/// the rule applies to.
async fn check_rule_json_paths(
    tx: &deadpool_postgres::Transaction<'_>,
    c: &Collection,
) -> Result<(), WriteError> {
    let mut rules: Vec<&str> = RuleAction::ALL.iter().filter_map(|a| c.rule(*a)).collect();
    if let Some(auth) = c.auth_options() {
        rules.extend(
            [auth.auth_rule.as_deref(), auth.manage_rule.as_deref()]
                .into_iter()
                .flatten(),
        );
        rules.push(&auth.mfa.rule);
    }
    for path in rules
        .iter()
        .flat_map(|rule| crate::filter::json_paths(rule))
    {
        if let Err(e) = tx.execute("SELECT $1::text::jsonpath", &[&path]).await {
            return Err(match e.as_db_error() {
                Some(db) if crate::error::invalid_json_path(db) => WriteError::Conflict(format!(
                    "A rule of {:?} has an invalid jsonPath() expression: {}.",
                    c.name,
                    db.message()
                )),
                _ => e.into(),
            });
        }
    }
    Ok(())
}

async fn apply_one(
    tx: &deadpool_postgres::Transaction<'_>,
    change: &Change<'_>,
    key: Option<&SecretsKey>,
) -> Result<(), WriteError> {
    let statements = match change {
        Change::Create(c) => schema::create(c),
        Change::Update { old, new } => schema::update(old, new),
        Change::Delete(c) => schema::drop(c),
    };
    // what a change of the collection does to its rows is not a change of its records
    tx.batch_execute("SET LOCAL slonbase.history = off").await?;
    for statement in &statements {
        tracing::debug!(%statement, "collection DDL");
        tx.batch_execute(statement).await?;
    }
    if let Change::Update { old, new } = change
        && let Some(statement) = schema::history_fields(old, new)
    {
        tx.batch_execute(&statement).await?;
    }
    tx.batch_execute("SET LOCAL slonbase.history = on").await?;
    // turning history on marks where what others may read starts: what was kept before, while it
    // was off, can belong to a deleted record whose id was used again
    let started = match change {
        Change::Create(c) => c.history.as_ref().map(|_| &c.id),
        Change::Update { old, new } if old.history.is_none() => {
            new.history.as_ref().map(|_| &new.id)
        }
        _ => None,
    };
    if let Some(id) = started {
        tx.execute(
            "INSERT INTO _slonbase.history (collection_id, record_id, action) VALUES ($1, '', 'start')",
            &[id],
        )
        .await?;
    }

    match change {
        Change::Create(c) => insert_metadata_with(tx, c, key).await?,
        Change::Update { new, .. } => {
            tx.execute(
                "UPDATE _slonbase.collections SET name = $2, data = $3, updated = now() WHERE id = $1",
                &[&new.id, &new.name, &stored_json(new, key)],
            )
            .await?;
        }
        Change::Delete(c) => {
            tx.execute("DELETE FROM _slonbase.collections WHERE id = $1", &[&c.id])
                .await?;
            tx.execute(
                "DELETE FROM _slonbase.history WHERE collection_id = $1",
                &[&c.id],
            )
            .await?;
            // OTPs and MFA sessions go with the collection (foreign keys); linked accounts
            // are rows of a collection
            tx.execute(
                &format!(
                    r#"DELETE FROM {} WHERE "collectionRef" = $1"#,
                    super::system::EXTERNAL_AUTHS_TABLE
                ),
                &[&c.id],
            )
            .await?;
        }
    }
    Ok(())
}

pub enum Change<'a> {
    Create(&'a Collection),
    Update {
        old: &'a Collection,
        new: &'a Collection,
    },
    Delete(&'a Collection),
}

/// A stored file of a file field that a change removed, to delete once the change commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedFile {
    pub collection_id: String,
    pub record_id: String,
    pub name: String,
}

/// What applying changes did.
pub struct Applied {
    /// The registry as it is after the changes.
    pub registry: Registry,
    /// The files of the file fields the changes removed (their columns are gone).
    pub removed_files: Vec<RemovedFile>,
    /// The views (ids) the caller said it would make again, that couldn't be rebuilt from their
    /// old queries: they are missing until it does.
    pub unbuilt_views: Vec<String>,
}

/// Applies a validated change and returns the reloaded registry.
pub async fn apply_with(
    pool: &Pool,
    change: Change<'_>,
    key: Option<&SecretsKey>,
) -> Result<Applied, WriteError> {
    apply_all_with(pool, vec![change], key).await
}

/// Applies validated changes in one transaction and returns the reloaded registry.
pub async fn apply_all_with(
    pool: &Pool,
    changes: Vec<Change<'_>>,
    key: Option<&SecretsKey>,
) -> Result<Applied, WriteError> {
    let mut client = pool.get().await.map_err(describe_pool_error)?;
    let tx = client.transaction().await?;
    // a schema change may build an index on, or rewrite, a large table
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    let applied = apply_in_with(&tx, changes, key).await?;
    tx.commit().await?;
    Ok(applied)
}

/// Applies validated changes in the caller's transaction and returns the registry as it is
/// in it. Other instances reload their collections when the transaction commits.
pub async fn apply_in_with(
    tx: &deadpool_postgres::Transaction<'_>,
    changes: Vec<Change<'_>>,
    key: Option<&SecretsKey>,
) -> Result<Applied, WriteError> {
    apply_in_with_views_pending(tx, changes, key, &[]).await
}

/// [`apply_in_with`] for a change whose views (by id) are applied by the caller next: they are
/// rebuilt from the queries they have, and when the change made one of those wrong (a column a
/// view reads is renamed, and the view's query is updated to the new name in the same import)
/// the view is left out, and reported in [`Applied::unbuilt_views`].
pub async fn apply_in_with_views_pending(
    tx: &deadpool_postgres::Transaction<'_>,
    changes: Vec<Change<'_>>,
    key: Option<&SecretsKey>,
    pending_views: &[String],
) -> Result<Applied, WriteError> {
    let read: Vec<&Collection> = changes
        .iter()
        .filter_map(|change| match change {
            Change::Update { old, .. } | Change::Delete(old) => Some(*old),
            Change::Create(_) => None,
        })
        .collect();
    lock_and_check_unchanged(tx, &read).await?;
    let mut written = Vec::new();
    let mut deleted = Vec::new();
    for change in &changes {
        match change {
            Change::Create(c) => written.push((None, *c)),
            Change::Update { old, new } => written.push((Some(*old), *new)),
            Change::Delete(c) => deleted.push(*c),
        }
    }
    let applied = apply_checked_with_views_pending(tx, changes, key, pending_views).await?;
    check_relation_targets(&applied.registry, &written, &deleted)?;
    Ok(applied)
}

/// The checks of relations between collections that a change was validated with, made again on
/// `after` (the collections as the change leaves them, read under the schema lock): another
/// instance may have deleted a collection, or added a relation to one, since they were read.
pub(crate) fn check_relation_targets(
    after: &Registry,
    written: &[(Option<&Collection>, &Collection)],
    deleted: &[&Collection],
) -> Result<(), WriteError> {
    let target = |field: &super::model::Field| match &field.kind {
        FieldKind::Relation(options) => Some(options.collection_id.clone()),
        _ => None,
    };
    let missing = written.iter().any(|(old, new)| {
        new.fields.iter().any(|field| {
            target(field).is_some_and(|id| {
                // (one that already pointed at it is the concern of whoever deletes it)
                let added = old
                    .and_then(|old| old.field_by_id(&field.id))
                    .and_then(target)
                    .as_ref()
                    != Some(&id);
                added && after.by_id(&id).is_none()
            })
        })
    });
    let referred = deleted
        .iter()
        .any(|c| after.by_id(&c.id).is_none() && !after.references_to(&c.id).is_empty());
    if missing || referred {
        return Err(WriteError::Changed(
            "another request changed a related collection; try again".to_string(),
        ));
    }
    Ok(())
}

/// [`apply_in_with_views_pending`] for a caller that applied [`lock_and_check_unchanged`] to
/// the collections its changes were built on, and applies them in several passes of one
/// transaction: the collections its earlier passes wrote (the views they rebuilt) are no
/// longer as it read them.
pub async fn apply_checked_with_views_pending(
    tx: &deadpool_postgres::Transaction<'_>,
    mut changes: Vec<Change<'_>>,
    key: Option<&SecretsKey>,
    pending_views: &[String],
) -> Result<Applied, WriteError> {
    // views go after the tables they read, and are dropped before them
    changes.sort_by_key(|change| match change {
        Change::Delete(c) if c.is_view() => 0,
        Change::Delete(_) => 1,
        Change::Create(c) | Change::Update { new: c, .. } if !c.is_view() => 2,
        _ => 3,
    });
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
        .await?;

    // the views the change deletes go first: the views it keeps may read them (a kept view
    // can't be dropped, to be made again, while one that reads it is still there)
    let mut view_deletes = Vec::new();
    changes.retain(|change| match change {
        Change::Delete(c) if c.is_view() => {
            view_deletes.push(*c);
            false
        }
        _ => true,
    });
    for view in view_deletes {
        apply_one(tx, &Change::Delete(view), key).await?;
    }

    // Table changes run with the other view collections dropped, so PostgreSQL's view
    // dependencies never block them; the views are then recreated from their queries
    // (and their fields re-inferred). A view the change breaks fails the whole change.
    // (only a table that goes, or whose name or columns change, can change what a view reads
    // or holds; a save of its rules or indexes, or a new table, leaves the views as they are)
    let touches_tables = changes.iter().any(|change| match change {
        Change::Create(_) => false,
        Change::Delete(c) => !c.is_view(),
        Change::Update { old, new } => !new.is_view() && changes_columns(old, new),
    });
    let mut rebuild: Vec<(Collection, bool)> = Vec::new();
    let mut unbuilt_views: Vec<String> = Vec::new();
    // a view that is replaced can't be dropped while another reads it: the views that read it
    // (and those that read them) are dropped meanwhile and made again from their queries
    let changed_views: Vec<(&Collection, &Collection)> = changes
        .iter()
        .filter_map(|change| match change {
            // (one that stays as it is in PostgreSQL, a materialized view whose rules alone
            // change, isn't made again)
            Change::Update { old, new }
                if new.is_view() && *old != *new && !schema::update(old, new).is_empty() =>
            {
                Some((*old, *new))
            }
            _ => None,
        })
        .collect();
    if !touches_tables && !changed_views.is_empty() {
        let changed: Vec<&str> = changes
            .iter()
            .map(|change| match change {
                Change::Create(c) | Change::Delete(c) => c.id.as_str(),
                Change::Update { new, .. } => new.id.as_str(),
            })
            .collect();
        let all = load_with(tx, key).await?;
        // (a view is read by its name as it was: the old one, when it is renamed)
        let mut names: Vec<String> = changed_views
            .iter()
            .flat_map(|(old, new)| [old.name.to_lowercase(), new.name.to_lowercase()])
            .collect();
        let mut readers: Vec<Arc<Collection>> = Vec::new();
        loop {
            let before = readers.len();
            for view in all.all().iter().filter(|c| c.is_view()) {
                if changed.contains(&view.id.as_str()) || readers.iter().any(|r| r.id == view.id) {
                    continue;
                }
                let query = view.view_query.clone().unwrap_or_default().to_lowercase();
                if names.iter().any(|n| super::tx::mentions(&query, n)) {
                    names.push(view.name.to_lowercase());
                    readers.push(view.clone());
                }
            }
            if readers.len() == before {
                break;
            }
        }
        // (dropped after the ones that read them, made again before: the loops below order them)
        for view in &readers {
            rebuild.push((view.as_ref().clone(), pending_views.contains(&view.id)));
        }
        drop_views(tx, readers.iter().map(|v| v.as_ref())).await?;
    }
    if touches_tables {
        let changed: Vec<&str> = changes
            .iter()
            .map(|change| match change {
                Change::Create(c) | Change::Delete(c) => c.id.as_str(),
                Change::Update { new, .. } => new.id.as_str(),
            })
            .collect();
        let to_drop: Vec<Arc<Collection>> = load_with(tx, key)
            .await?
            .all()
            .iter()
            .filter(|c| c.is_view() && !changed.contains(&c.id.as_str()))
            .cloned()
            .collect();
        for view in &to_drop {
            rebuild.push((view.as_ref().clone(), pending_views.contains(&view.id)));
        }
        // (a view that others read is dropped after them)
        drop_views(tx, to_drop.iter().map(|v| v.as_ref())).await?;
    }

    for change in &changes {
        if let Change::Create(c) | Change::Update { new: c, .. } = change {
            check_rule_json_paths(tx, c).await?;
            if let Some(reason) = super::time_series::unsupported(tx, c).await? {
                return Err(WriteError::Conflict(reason));
            }
        }
    }

    let mut removed_files = Vec::new();
    for change in &changes {
        if let Change::Update { old, new } = change {
            removed_files.extend(files_of_removed_fields(tx, old, new).await?);
        }
        apply_one(tx, change, key).await?;
    }
    // the views are made again the same way: one that reads another waits until it is there
    // (a view of the caller's that its old query no longer allows is left out, see above)
    while !rebuild.is_empty() {
        let before = rebuild.len();
        let mut left = Vec::new();
        for (mut view, pending) in rebuild {
            tx.batch_execute("SAVEPOINT rebuild_view").await?;
            match rebuild_view(tx, &mut view, key).await {
                Ok(()) => tx.batch_execute("RELEASE SAVEPOINT rebuild_view").await?,
                Err(WriteError::Conflict(message)) => {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT rebuild_view")
                        .await?;
                    tx.batch_execute("RELEASE SAVEPOINT rebuild_view").await?;
                    left.push((view, pending, message));
                }
                Err(other) => return Err(other),
            }
        }
        if left.len() == before {
            // none could be made: what is left is broken
            for (view, pending, message) in left {
                if pending {
                    unbuilt_views.push(view.id.clone());
                } else {
                    return Err(WriteError::Conflict(message));
                }
            }
            break;
        }
        rebuild = left.into_iter().map(|(v, p, _)| (v, p)).collect();
    }

    // recorded with the change, so that the cleanup removes the files if this server can't
    // once it has committed (see `records::files::remove_pending`)
    if !removed_files.is_empty() {
        let rows: Vec<_> = removed_files
            .iter()
            .map(|f| {
                let (collection, record) = (f.collection_id.as_str(), f.record_id.as_str());
                (collection, record, Some(f.name.as_str()))
            })
            .collect();
        let batch = crate::ids::uuid_v7();
        crate::records::files::note_removals(tx, &batch, &rows).await?;
    }

    let registry = load_with(tx, key).await?;
    // other instances reload their collections when this commits
    crate::cluster::send(tx, &crate::cluster::Message::Collections).await?;
    Ok(Applied {
        registry,
        removed_files,
        unbuilt_views,
    })
}

/// Takes the schema lock and refuses the changes made to `read` (the collections as a change was
/// checked against them) when another instance changed or deleted one of them since it was read:
/// the lock is held now, so what is stored is what the change would be applied on. A
/// collection's `updated` stamp says whether it changed.
pub async fn lock_and_check_unchanged(
    tx: &deadpool_postgres::Transaction<'_>,
    read: &[&Collection],
) -> Result<(), WriteError> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
        .await?;
    // (the stamp is milliseconds, and the time a change's transaction began: two changes that
    // began in the same millisecond can't be told apart, which a stale reader would also need)
    let read: Vec<&Collection> = read
        .iter()
        .copied()
        // (a collection that was never stored has no stamp: none of the callers builds one)
        .filter(|old| !old.updated.is_empty())
        .collect();
    if read.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = read.iter().map(|old| old.id.as_str()).collect();
    let rows = tx
        .query(
            &format!(
                "SELECT id, {} FROM _slonbase.collections WHERE id = ANY($1)",
                datetime::sql_format("updated")
            ),
            &[&ids],
        )
        .await?;
    let stored: std::collections::HashMap<String, String> =
        rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    if read
        .iter()
        .any(|old| stored.get(&old.id) != Some(&old.updated))
    {
        return Err(WriteError::Changed(
            "the collection was changed by another request; try again".to_string(),
        ));
    }
    Ok(())
}

/// Drops the `views`, each after the views that read it: PostgreSQL refuses to drop a view that
/// another reads, and the collections come in no such order, so the ones it refuses for that
/// wait until the others are gone. Any other error fails at once. When a round drops none, the
/// refusal returned is that of a view none of the others left reads, if there is one: what
/// still reads it is outside slonbase.
pub(crate) async fn drop_views(
    tx: &deadpool_postgres::Transaction<'_>,
    views: impl IntoIterator<Item = &Collection>,
) -> Result<(), tokio_postgres::Error> {
    let mut to_drop: Vec<&Collection> = views.into_iter().collect();
    while !to_drop.is_empty() {
        let before = to_drop.len();
        let mut left = Vec::new();
        let mut refusals = Vec::new();
        for view in to_drop {
            tx.batch_execute("SAVEPOINT drop_view").await?;
            let mut dropped = Ok(());
            for statement in schema::drop(view) {
                if let Err(e) = tx.batch_execute(&statement).await {
                    dropped = Err(e);
                    break;
                }
            }
            match dropped {
                Ok(()) => tx.batch_execute("RELEASE SAVEPOINT drop_view").await?,
                Err(e) if e.code() == Some(&SqlState::DEPENDENT_OBJECTS_STILL_EXIST) => {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT drop_view").await?;
                    tx.batch_execute("RELEASE SAVEPOINT drop_view").await?;
                    refusals.push(e);
                    left.push(view);
                }
                Err(e) => return Err(e),
            }
        }
        if left.len() == before {
            let outside = left
                .iter()
                .position(|v| !left.iter().any(|o| o.id != v.id && view_reads(o, &v.name)));
            return Err(refusals.swap_remove(outside.unwrap_or(0)));
        }
        to_drop = left;
    }
    Ok(())
}

/// Whether the query of `view` names the collection `name` (looked for in its text, so a
/// column of that name counts too; comments and quoted strings are left out).
pub(crate) fn view_reads(view: &Collection, name: &str) -> bool {
    let query = without_comments_and_strings(view.view_query.as_deref().unwrap_or_default());
    super::tx::mentions(&query.to_lowercase(), &name.to_lowercase())
}

/// `sql` with its comments (`--` and nested `/* */`), single-quoted strings (also `E'..'` with
/// backslash escapes) and dollar-quoted strings (`$$..$$`, `$tag$..$tag$`) replaced by a space,
/// so that what is written in them isn't taken for a name. Quoted identifiers stay.
fn without_comments_and_strings(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '-' if next == Some('-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                out.push(' ');
            }
            '/' if next == Some('*') => {
                i += 2;
                let mut depth = 1;
                while depth > 0 && i < chars.len() {
                    match (chars[i], chars.get(i + 1).copied()) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                out.push(' ');
            }
            '\'' => {
                // `E'..'` takes a backslash as an escape: `\'` doesn't end it
                let escapes =
                    out.ends_with(['e', 'E']) && !out.chars().rev().nth(1).is_some_and(word);
                i += 1;
                while i < chars.len() {
                    if escapes && chars[i] == '\\' {
                        i += 2;
                    } else if chars[i] == '\'' {
                        // a doubled quote is one inside the string
                        if chars.get(i + 1) == Some(&'\'') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if escapes {
                    out.pop();
                }
                out.push(' ');
            }
            '$' if !out.chars().next_back().is_some_and(word) => {
                // `$tag$` opens a string that ends at the next `$tag$`
                let tag_len = match chars.get(i + 1) {
                    Some(c) if c.is_alphabetic() || *c == '_' => {
                        chars[i + 1..].iter().take_while(|c| word(**c)).count()
                    }
                    _ => 0,
                };
                if chars.get(i + 1 + tag_len) == Some(&'$') {
                    let tag: String = chars[i..i + tag_len + 2].iter().collect();
                    let rest: String = chars[i + tag.chars().count()..].iter().collect();
                    let end = rest.find(&tag).map_or(rest.len(), |at| at + tag.len());
                    i += tag.chars().count() + rest[..end].chars().count();
                    out.push(' ');
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            '"' => {
                out.push(c);
                i += 1;
                while i < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                    if chars[i - 1] == '"' {
                        break;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Whether the change from `old` to `new` renames the table or changes its fields (also in
/// what needs no DDL, a field that becomes hidden say: the views built on it follow).
pub(super) fn changes_columns(old: &Collection, new: &Collection) -> bool {
    old.name != new.name || old.fields != new.fields || old.time_series != new.time_series
}

/// The stored files that the change from `old` to `new` leaves without a record: those of the
/// file fields that `new` no longer has, and all but the last of a field that takes one file
/// now. Read before the columns change.
async fn files_of_removed_fields(
    tx: &deadpool_postgres::Transaction<'_>,
    old: &Collection,
    new: &Collection,
) -> Result<Vec<RemovedFile>, WriteError> {
    let mut files = Vec::new();
    if old.is_view() {
        return Ok(files);
    }
    let table = schema::table_ref(&old.name);
    for field in &old.fields {
        if !matches!(field.kind, FieldKind::File(_)) {
            continue;
        }
        let kept = new.fields.iter().find(|f| f.id == field.id);
        // a field that now takes one file keeps the last of each record's
        let narrowed = field.is_multi() && kept.is_some_and(|f| !f.is_multi());
        if kept.is_some() && !narrowed {
            continue;
        }
        let column = crate::filter::quote_ident(&field.name);
        let sql = if narrowed {
            // (held from here, so that no write adds a file before the column is changed)
            tx.batch_execute(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
                .await?;
            format!(
                "SELECT t.id, v FROM {table} t, jsonb_array_elements_text(t.{column}) v \
                 WHERE v IS DISTINCT FROM t.{column} ->> -1"
            )
        } else if field.is_multi() {
            format!("SELECT t.id, v FROM {table} t, jsonb_array_elements_text(t.{column}) v")
        } else {
            format!("SELECT id, {column} FROM {table} WHERE {column} <> ''")
        };
        for row in tx.query(&sql, &[]).await? {
            files.push(RemovedFile {
                collection_id: old.id.clone(),
                record_id: row.get(0),
                name: row.get(1),
            });
        }
    }
    Ok(files)
}

// The signatures before encryption at rest (1.3), kept for programs using the library: they
// read and write without an encryption key (an installation using one needs the `_with` forms).

/// [`load_with`] without an encryption key.
pub async fn load(client: &impl GenericClient) -> Result<Registry> {
    load_with(client, None).await
}

/// [`load_from_pool_with`] without an encryption key.
pub async fn load_from_pool(pool: &Pool) -> Result<Registry> {
    load_from_pool_with(pool, None).await
}

/// [`insert_metadata_with`] without an encryption key.
pub async fn insert_metadata(
    client: &impl GenericClient,
    c: &Collection,
) -> Result<(), tokio_postgres::Error> {
    insert_metadata_with(client, c, None).await
}

/// [`apply_with`] without an encryption key.
pub async fn apply(pool: &Pool, change: Change<'_>) -> Result<Applied, WriteError> {
    apply_with(pool, change, None).await
}

/// [`apply_all_with`] without an encryption key.
pub async fn apply_all(pool: &Pool, changes: Vec<Change<'_>>) -> Result<Applied, WriteError> {
    apply_all_with(pool, changes, None).await
}

/// [`apply_in_with`] without an encryption key.
pub async fn apply_in(
    tx: &deadpool_postgres::Transaction<'_>,
    changes: Vec<Change<'_>>,
) -> Result<Applied, WriteError> {
    apply_in_with(tx, changes, None).await
}

/// [`heal_views_with`] without an encryption key.
pub async fn heal_views(pool: &Pool) -> Result<()> {
    heal_views_with(pool, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(query: &str) -> Collection {
        serde_json::from_value(serde_json::json!({
            "id": "pbc_1", "name": "v", "type": "view", "viewQuery": query, "fields": [],
        }))
        .unwrap()
    }

    #[test]
    fn a_view_reads_what_its_query_names_outside_comments_and_strings() {
        let reads = |query: &str| view_reads(&reading(query), "titles");
        assert!(reads("SELECT id FROM titles"));
        assert!(reads("SELECT id FROM \"titles\" -- note"));
        assert!(!reads("SELECT id FROM posts /* titles */"));
        assert!(!reads("SELECT id FROM posts /* a /* nested */ titles */"));
        assert!(!reads("SELECT id FROM posts -- titles\n"));
        assert!(!reads("SELECT 'it''s titles' AS t FROM posts"));
        // a name after a comment or string still counts
        assert!(reads("SELECT '-- x' AS t FROM /* c */ titles"));
        assert!(reads("SELECT id FROM posts -- c\nJOIN titles USING (id)"));
        // a quote inside an escaped or dollar-quoted string doesn't end it early or begin one
        let reads = |query: &str| view_reads(&reading(query), "late");
        assert!(reads("SELECT id, E'it\\'s' AS title FROM late"));
        assert!(reads("SELECT id, $$'$$ AS title FROM late"));
        assert!(reads("SELECT id, $a$ $$ ' $a$ AS title FROM late"));
        assert!(reads("SELECT id, 'it''s' AS title FROM late"));
        assert!(!reads("SELECT E'a\\'late' AS title FROM posts"));
        assert!(!reads("SELECT $t$ late $$ $t$ AS title FROM posts"));
        // `$1` is a parameter and `e'` ends a word: neither opens a string
        assert!(reads("SELECT $1 AS a, name'x' FROM late"));
    }
}
