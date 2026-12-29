//! Repairs collection tables whose indexes, constraints or generated columns aren't what their
//! collection defines. Versions up to 2.8.1 left them on the old column when a save gave a
//! field's name to another field: the definition read the same, so nothing was made again.
//!
//! What the definition makes is found by making it on an empty temporary copy of the table and
//! comparing PostgreSQL's own reading of both, so only a difference in meaning counts.

use std::collections::BTreeSet;

use anyhow::Result;
use deadpool_postgres::{Pool, Transaction};

use super::indexes::Index;
use super::model::{Collection, Field};
use super::schema;
use super::store::{self, Registry, WriteError};
use crate::db::describe_pool_error;
use crate::filter::quote_ident;
use crate::migrations::SCHEMA_LOCK_KEY;
use crate::secrets::SecretsKey;

/// The temporary table the definitions are made on.
const EXPECTED: &str = "pg_temp._slonbase_expected";

/// What of a table differs from its collection's definition.
struct Drift<'a> {
    generated: Vec<&'a Field>,
    indexes: Vec<Index>,
    constraints: Vec<(String, String)>,
}

impl Drift<'_> {
    fn is_empty(&self) -> bool {
        self.generated.is_empty() && self.indexes.is_empty() && self.constraints.is_empty()
    }
}

fn has_definitions(c: &Collection) -> bool {
    // (a materialized view has indexes of its own)
    (!c.is_view() || c.materialized)
        && (!c.indexes.is_empty()
            || !c.constraints.is_empty()
            || c.fields.iter().any(Field::is_generated))
}

/// Makes the indexes, constraints and generated columns that differ from their definitions
/// again, and returns how many tables were repaired. One that can't be made (the records
/// already break it) is left as it is and reported in the log. It looks first without the
/// schema lock, which is taken only to repair.
pub(super) async fn repair(pool: &Pool, key: Option<&SecretsKey>) -> Result<usize> {
    let mut client = pool.get().await.map_err(describe_pool_error)?;
    let registry = super::store::load_with(&client, key).await?;
    let mut repaired = 0;
    for c in registry.all().iter().filter(|c| has_definitions(c)) {
        let tx = begin(&mut client).await?;
        let drift = find(&tx, c).await;
        tx.rollback().await?;
        match drift {
            Ok(drift) if drift.is_empty() => continue,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(collection = %c.name, ?error,
                    "the indexes and constraints of a collection could not be checked");
                continue;
            }
        }
        let tx = begin(&mut client).await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
            .await?;
        // (again under the lock: a change of the collection, or another instance, may have
        // been first)
        let current = super::store::load_with(&tx, key).await?;
        let Some(c) = current.by_id(&c.id) else {
            continue;
        };
        let drift = find(&tx, c).await?;
        if drift.is_empty() {
            continue;
        }
        remake(&tx, &current, c, drift, key).await?;
        tx.commit().await?;
        repaired += 1;
    }
    Ok(repaired)
}

async fn begin(client: &mut deadpool_postgres::Client) -> Result<Transaction<'_>> {
    let tx = client.transaction().await?;
    // (an index of a large table takes as long as it takes; a lock on it must not hold the
    // start for ever)
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    tx.batch_execute("SET LOCAL lock_timeout = '30s'").await?;
    Ok(tx)
}

/// Runs `sql` in a savepoint, so that a failure leaves the transaction as it was.
async fn attempt(tx: &Transaction<'_>, sql: &str) -> Result<(), tokio_postgres::Error> {
    tx.batch_execute("SAVEPOINT attempt").await?;
    let result = tx.batch_execute(sql).await;
    if result.is_err() {
        tx.batch_execute("ROLLBACK TO SAVEPOINT attempt").await?;
    }
    tx.batch_execute("RELEASE SAVEPOINT attempt").await?;
    result
}

async fn find<'a>(tx: &Transaction<'_>, c: &'a Collection) -> Result<Drift<'a>> {
    let table = schema::table_ref(&c.name);
    tx.batch_execute("SAVEPOINT expected").await?;
    // (the columns with their types and collations, and nothing else)
    tx.batch_execute(&format!(
        "CREATE TEMPORARY TABLE _slonbase_expected (LIKE {table})"
    ))
    .await?;
    let mut drift = Drift {
        generated: Vec::new(),
        indexes: Vec::new(),
        constraints: Vec::new(),
    };

    let generated: Vec<&Field> = c.fields.iter().filter(|f| f.is_generated()).collect();
    for field in &generated {
        tx.batch_execute(&format!(
            "ALTER TABLE {EXPECTED} DROP COLUMN IF EXISTS {}",
            quote_ident(&field.name)
        ))
        .await?;
    }
    for field in generated {
        let add = format!(
            "ALTER TABLE {EXPECTED} ADD COLUMN {}",
            schema::column_def(c, field)
        );
        attempt(tx, &add).await?;
        if expression(tx, &table, &field.name).await?
            != expression(tx, EXPECTED, &field.name).await?
        {
            drift.generated.push(field);
        }
    }
    for index in schema::parsed_indexes(c) {
        attempt(tx, &index.to_postgres_sql(EXPECTED)).await?;
        if index_of(tx, &table, &index.name).await? != index_of(tx, EXPECTED, &index.name).await? {
            drift.indexes.push(index);
        }
    }
    for (name, sql) in schema::constraint_definitions(c) {
        attempt(tx, &schema::add_constraint(EXPECTED, &name, &sql)).await?;
        if constraint_of(tx, &table, &name).await? != constraint_of(tx, EXPECTED, &name).await? {
            drift.constraints.push((name, sql));
        }
    }
    tx.batch_execute("ROLLBACK TO SAVEPOINT expected; RELEASE SAVEPOINT expected")
        .await?;
    Ok(drift)
}

/// The expression of the generated column of a table, if it is one.
async fn expression(tx: &Transaction<'_>, table: &str, column: &str) -> Result<Option<String>> {
    Ok(tx
        .query_opt(
            "SELECT pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a
             JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE a.attrelid = to_regclass($1) AND a.attname = $2 AND a.attgenerated <> ''",
            &[&table, &column],
        )
        .await?
        .map(|row| row.get(0)))
}

/// Whether the table's index of that name is unique, and what it is on (its definition after
/// the names of the index and table).
async fn index_of(tx: &Transaction<'_>, table: &str, name: &str) -> Result<Option<(bool, String)>> {
    Ok(tx
        .query_opt(
            "SELECT i.indisunique, pg_get_indexdef(i.indexrelid) FROM pg_index i
             JOIN pg_class c ON c.oid = i.indexrelid
             WHERE i.indrelid = to_regclass($1) AND c.relname = $2",
            &[&table, &name],
        )
        .await?
        .map(|row| {
            let definition: String = row.get(1);
            let on = definition.find(" USING ").unwrap_or(0);
            (row.get(0), definition[on..].to_string())
        }))
}

async fn constraint_of(tx: &Transaction<'_>, table: &str, name: &str) -> Result<Option<String>> {
    Ok(tx
        .query_opt(
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint
             WHERE conrelid = to_regclass($1) AND conname = $2",
            &[&table, &name],
        )
        .await?
        .map(|row| row.get(0)))
}

/// Makes what differs again, each part in a savepoint: one that fails leaves the table as it
/// was and is reported.
async fn remake(
    tx: &Transaction<'_>,
    all: &Registry,
    c: &Collection,
    mut drift: Drift<'_>,
    key: Option<&SecretsKey>,
) -> Result<()> {
    let table = schema::table_ref(&c.name);
    let warn = |what: &str, name: &str, reason: &str| {
        tracing::warn!(collection = %c.name, %name, %reason,
            "{what} differs from its definition and could not be made again, so it is left \
             as it is; correct what the reason names (records that break the definition, or \
             an object of your own that depends on it) and restart");
    };

    // a generated column is dropped to be made again, and what reads it goes with it: those
    // are made with the column, all or nothing
    let columns: BTreeSet<&str> = drift.generated.iter().map(|f| f.name.as_str()).collect();
    let reads = |name: &str| columns.iter().any(|n| n.eq_ignore_ascii_case(name));
    let with_column: Vec<Index> = schema::parsed_indexes(c)
        .into_iter()
        .filter(|index| schema::index_reads(index, reads))
        .collect();
    let checked_with_column: Vec<(String, String)> = schema::constraint_definitions(c)
        .into_iter()
        .filter(|(name, _)| {
            c.constraints
                .iter()
                .any(|k| k.name == *name && k.fields().iter().any(|f| reads(f)))
        })
        .collect();
    drift.indexes.retain(|index| !with_column.contains(index));
    drift
        .constraints
        .retain(|constraint| !checked_with_column.contains(constraint));

    for index in &drift.indexes {
        let mut statements = Vec::new();
        // (only this table's: the name may be gone, with a column it was on)
        if index_of(tx, &table, &index.name).await?.is_some() {
            statements.push(format!(
                "DROP INDEX {}.{}",
                schema::DATA_SCHEMA,
                quote_ident(&index.name)
            ));
        }
        statements.push(index.to_postgres_sql(&table));
        match attempt(tx, &statements.join("; ")).await {
            Ok(()) => tracing::warn!(collection = %c.name, index = %index.name,
                "made an index again as its collection defines it"),
            Err(error) => warn("an index", &index.name, &reason(&error.into())),
        }
    }
    for (name, sql) in &drift.constraints {
        let statements = [
            drop_constraint(&table, name),
            schema::add_constraint(&table, name, sql),
        ];
        match attempt(tx, &statements.join("; ")).await {
            Ok(()) => tracing::warn!(collection = %c.name, constraint = %name,
                "made a constraint again as its collection defines it"),
            Err(error) => warn("a constraint", name, &reason(&error.into())),
        }
    }

    // (last: making views again changes the search path of the transaction)
    if drift.generated.is_empty() {
        return Ok(());
    }
    let mut statements: Vec<String> = checked_with_column
        .iter()
        .map(|(name, _)| drop_constraint(&table, name))
        .collect();
    // (an index of that name that PostgreSQL holds on another column outlives the drop)
    for index in &with_column {
        if index_of(tx, &table, &index.name).await?.is_some() {
            statements.push(format!(
                "DROP INDEX {}.{}",
                schema::DATA_SCHEMA,
                quote_ident(&index.name)
            ));
        }
    }
    for field in &drift.generated {
        statements.push(format!(
            "ALTER TABLE {table} DROP COLUMN IF EXISTS {}",
            quote_ident(&field.name)
        ));
        statements.push(format!(
            "ALTER TABLE {table} ADD COLUMN {}",
            schema::column_def(c, field)
        ));
    }
    statements.extend(with_column.iter().map(|i| i.to_postgres_sql(&table)));
    statements.extend(
        checked_with_column
            .iter()
            .map(|(name, sql)| schema::add_constraint(&table, name, sql)),
    );
    tx.batch_execute("SAVEPOINT generated").await?;
    match remake_under_views(tx, all, c, &statements.join("; "), key).await {
        Ok(()) => {
            tx.batch_execute("RELEASE SAVEPOINT generated").await?;
            tracing::warn!(collection = %c.name, columns = ?columns,
                "made generated columns again as their collection defines them");
        }
        Err(error) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT generated; RELEASE SAVEPOINT generated")
                .await?;
            warn(
                "a generated column",
                &format!("{columns:?}"),
                &reason(&error),
            );
        }
    }
    Ok(())
}

/// Runs `sql` with the view collections that read the table, directly or through another view,
/// dropped, and makes them again: PostgreSQL won't drop a column that a view reads.
async fn remake_under_views(
    tx: &Transaction<'_>,
    all: &Registry,
    c: &Collection,
    sql: &str,
    key: Option<&SecretsKey>,
) -> Result<()> {
    let mut readers: Vec<&Collection> = Vec::new();
    let mut names = vec![c.name.clone()];
    loop {
        let before = readers.len();
        for view in all.all().iter().filter(|v| v.is_view()) {
            if !readers.iter().any(|r| r.id == view.id)
                && names.iter().any(|n| store::view_reads(view, n))
            {
                names.push(view.name.clone());
                readers.push(view);
            }
        }
        if readers.len() == before {
            break;
        }
    }
    store::drop_views(tx, readers.iter().copied()).await?;
    tx.batch_execute(sql).await?;

    // a view that reads another waits until that one is there
    let mut waiting: Vec<Collection> = readers.into_iter().cloned().collect();
    while !waiting.is_empty() {
        let before = waiting.len();
        let mut left = Vec::new();
        let mut refusal = None;
        for mut view in waiting {
            tx.batch_execute("SAVEPOINT rebuild_view").await?;
            match store::rebuild_view(tx, &mut view, key).await {
                Ok(()) => tx.batch_execute("RELEASE SAVEPOINT rebuild_view").await?,
                Err(error) => {
                    tx.batch_execute(
                        "ROLLBACK TO SAVEPOINT rebuild_view; RELEASE SAVEPOINT rebuild_view",
                    )
                    .await?;
                    refusal = Some(match error {
                        WriteError::Conflict(message) | WriteError::Changed(message) => {
                            anyhow::anyhow!(message)
                        }
                        WriteError::Other(error) => error,
                    });
                    left.push(view);
                }
            }
        }
        if left.len() == before {
            return Err(refusal.expect("a view that was left was refused"));
        }
        waiting = left;
    }
    // (instances that are up reload their collections: a view's fields may have changed)
    crate::cluster::send(tx, &crate::cluster::Message::Collections).await?;
    Ok(())
}

/// What PostgreSQL said, without the values of the records.
fn reason(error: &anyhow::Error) -> String {
    error
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::as_db_error)
        .map_or_else(|| error.to_string(), |db| db.message().to_string())
}

fn drop_constraint(table: &str, name: &str) -> String {
    format!(
        "ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {}",
        quote_ident(name)
    )
}
