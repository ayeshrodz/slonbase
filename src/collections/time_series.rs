//! Time-series collections: the table is partitioned by ranges of a date field, so that old
//! records go by dropping a partition. Partitions are made ahead of time; a default partition
//! takes what none covers, until upkeep gives it one of its own.
//!
//! With the `timescaledb` engine the table is a TimescaleDB hypertable instead: TimescaleDB
//! makes its chunks as records come, upkeep drops the old ones with `drop_chunks` (in the
//! extension's Apache-2 edition too) and, if asked, compresses those past `compressAfterDays`
//! (which needs its community edition, under the Timescale License).

use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use deadpool_postgres::Transaction;
use serde_json::json;

use super::model::{Collection, Engine, Interval, TimeSeriesOptions};
use super::schema::table_ref;
use crate::core::Core;
use crate::db::TextQuery;
use crate::filter::{Params, quote_ident};

/// The queue's kind for a collection's upkeep.
pub const QUEUE_KIND: &str = "timeseries.upkeep";
/// The constraint name the trigger refusing a change of the time raises.
pub const FIXED_TIME: &str = "_time_series_field";
/// The partitions made beyond the current one.
const AHEAD: usize = 3;
/// The most past periods one run gives partitions to (the next run goes on).
const ADOPTED_PER_RUN: i64 = 100;

/// The starts of the current period and those made ahead.
fn upcoming(interval: Interval, now: DateTime<Utc>) -> Vec<NaiveDate> {
    std::iter::successors(Some(interval.start_of(now.date_naive())), |start| {
        Some(interval.next(*start))
    })
    .take(AHEAD + 1)
    .collect()
}

fn prefix(c: &Collection) -> String {
    format!("_ts_{}_", c.id)
}

fn partition_ref(c: &Collection, start: NaiveDate) -> String {
    table_ref(&format!("{}{}", prefix(c), start.format("%Y%m%d")))
}

fn sequence_ref(c: &Collection) -> String {
    table_ref(&format!("{}seq", prefix(c)))
}

fn default_partition(c: &Collection) -> String {
    table_ref(&format!("{}default", prefix(c)))
}

fn bound(day: NaiveDate) -> String {
    format!("'{} 00:00:00+00'", day.format("%Y-%m-%d"))
}

fn partition_of(c: &Collection, interval: Interval, start: NaiveDate) -> String {
    format!(
        "CREATE TABLE {} PARTITION OF {} FOR VALUES FROM ({}) TO ({})",
        partition_ref(c, start),
        table_ref(&c.name),
        bound(start),
        bound(interval.next(start))
    )
}

/// What stands for the identity column of an ordinary collection's table (partitioned tables
/// take none before PostgreSQL 17).
pub fn sequence_column(c: &Collection) -> String {
    let sequence = sequence_ref(c).replace('\'', "''");
    format!("_seq BIGINT NOT NULL DEFAULT nextval('{sequence}')")
}

pub fn create_sequence(c: &Collection) -> String {
    format!("CREATE SEQUENCE {}", sequence_ref(c))
}

/// What follows `CREATE TABLE (...)` for a time series' table.
pub fn partition_clause(options: &TimeSeriesOptions) -> String {
    match options.engine {
        Engine::Native => format!(" PARTITION BY RANGE ({})", quote_ident(&options.field)),
        // (made a hypertable after)
        Engine::Timescaledb => String::new(),
    }
}

/// The table as a literal for TimescaleDB's functions, which take it as a `regclass`.
fn table_literal(c: &Collection) -> String {
    format!("'{}'", table_ref(&c.name).replace('\'', "''"))
}

/// The statements after the partitioned table is made.
pub fn partitions(c: &Collection, options: &TimeSeriesOptions) -> Vec<String> {
    let table = table_ref(&c.name);
    let time = quote_ident(&options.field);
    let mut statements = vec![format!(
        "ALTER SEQUENCE {} OWNED BY {table}._seq",
        sequence_ref(c)
    )];
    match options.engine {
        Engine::Native => {
            statements.push(format!(
                "CREATE TABLE {} PARTITION OF {table} DEFAULT",
                default_partition(c)
            ));
            statements.extend(
                upcoming(options.interval, Utc::now())
                    .into_iter()
                    .map(|start| partition_of(c, options.interval, start)),
            );
        }
        // (no index on the time of its own: as with PostgreSQL's partitions, the collection's
        // indexes say which there are)
        Engine::Timescaledb => statements.push(format!(
            "SELECT create_hypertable({}, by_range('{}', INTERVAL '{}'), \
             create_default_indexes => false)",
            table_literal(c),
            options.field.replace('\'', "''"),
            options.interval.length()
        )),
    }
    // (to the millisecond, which is what the API reads and writes back)
    statements.push(format!(
        "CREATE TRIGGER _slonbase_time BEFORE UPDATE ON {table} FOR EACH ROW \
         WHEN (date_trunc('milliseconds', OLD.{time}) IS DISTINCT FROM \
         date_trunc('milliseconds', NEW.{time})) EXECUTE FUNCTION _slonbase.time_fixed()"
    ));
    if options.compress_after_days > 0 {
        statements.push(compression_on(c, options));
    }
    statements
}

/// Has TimescaleDB compress the table's chunks (which upkeep then does), ordered by time.
fn compression_on(c: &Collection, options: &TimeSeriesOptions) -> String {
    let order = format!("{} DESC", quote_ident(&options.field)).replace('\'', "''");
    format!(
        "ALTER TABLE {} SET (timescaledb.compress, timescaledb.compress_orderby = '{order}', \
         timescaledb.compress_segmentby = '')",
        table_ref(&c.name)
    )
}

/// The statements turning compression on or off, the first before the other changes of the
/// table (a compressed chunk takes no change of a column's type) and the second after them
/// (nor, once compression is on, a new generated column).
pub fn compression_changes(old: &Collection, new: &Collection) -> (Vec<String>, Vec<String>) {
    let compressed = |c: &Collection| {
        c.time_series
            .as_ref()
            .filter(|o| o.engine == Engine::Timescaledb && o.compress_after_days > 0)
            .cloned()
    };
    match (compressed(old), compressed(new)) {
        (Some(_), None) => {
            let table = table_ref(&new.name);
            (
                vec![
                    format!(
                        "SELECT count(decompress_chunk(c, if_compressed => true)) \
                         FROM show_chunks({}) c",
                        table_literal(new)
                    ),
                    format!("ALTER TABLE {table} SET (timescaledb.compress = false)"),
                ],
                Vec::new(),
            )
        }
        (None, Some(options)) => (Vec::new(), vec![compression_on(new, &options)]),
        _ => (Vec::new(), Vec::new()),
    }
}

/// The TimescaleDB of the database: its version, and whether its build compresses (the
/// community edition, under the Timescale License; the Apache-2 edition doesn't).
pub async fn timescaledb(
    client: &impl deadpool_postgres::GenericClient,
) -> Result<Option<(String, bool)>, tokio_postgres::Error> {
    let row = client
        .query_opt(
            "SELECT extversion::text,
                    coalesce(current_setting('timescaledb.license', true), '') = 'timescale'
             FROM pg_extension WHERE extname = 'timescaledb'",
            &[],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Why the database can't keep `c` as it asks, if it can't: the `timescaledb` engine needs
/// the extension, and compression its community edition.
pub async fn unsupported(
    client: &impl deadpool_postgres::GenericClient,
    c: &Collection,
) -> Result<Option<String>, tokio_postgres::Error> {
    let Some(options) = c
        .time_series
        .as_ref()
        .filter(|o| o.engine == Engine::Timescaledb)
    else {
        return Ok(None);
    };
    Ok(match timescaledb(client).await? {
        None => Some(format!(
            "The time series {:?} is kept by TimescaleDB, which this database doesn't have: \
             install the extension and run CREATE EXTENSION timescaledb in it",
            c.name
        )),
        Some((_, false)) if options.compress_after_days > 0 => Some(format!(
            "The time series {:?} is compressed, which this database's TimescaleDB can't do: \
             compression comes with its community edition (under the Timescale License), \
             not the Apache-2 edition",
            c.name
        )),
        Some(_) => None,
    })
}

/// TimescaleDB locks no row of a compressed batch (`FOR UPDATE` fails), but it writes them: an
/// update that changes nothing takes the rows `where_sql` selects from the table (as `alias`)
/// out of their batches, and locks them (of a column no unique index has, which it would refuse
/// to write in a compressed chunk), before they are locked as any others. It tells no
/// one: realtime is off meanwhile. Nothing to do unless the table is compressed.
pub async fn unpack(
    client: &impl TextQuery,
    c: &Collection,
    alias: &str,
    where_sql: &str,
    params: &Params,
) -> Result<(), tokio_postgres::Error> {
    let compressed = c
        .time_series
        .as_ref()
        .is_some_and(|o| o.engine == Engine::Timescaledb && o.compress_after_days > 0);
    if !compressed {
        return Ok(());
    }
    let none = Params::default();
    let was: String = client
        .query_text_one(
            "SELECT coalesce(current_setting('slonbase.realtime', true), '')",
            &none,
        )
        .await?
        .get(0);
    client
        .query_text("SELECT set_config('slonbase.realtime', 'off', true)", &none)
        .await?;
    client
        .query_text(
            &format!(
                "UPDATE {} {alias} SET _seq = {alias}._seq WHERE {where_sql}",
                table_ref(&c.name)
            ),
            params,
        )
        .await?;
    let mut restore = Params::default();
    let value = restore.push(was);
    client
        .query_text(
            &format!("SELECT set_config('slonbase.realtime', {value}, true)"),
            &restore,
        )
        .await?;
    Ok(())
}

/// A hypertable's upkeep: drops the chunks older than the retention and compresses those
/// older than `compressAfterDays`. Returns whether records went.
async fn chunk_upkeep(
    tx: &Transaction<'_>,
    c: &Collection,
    options: &TimeSeriesOptions,
) -> anyhow::Result<bool> {
    let table = table_literal(c);
    let mut removed = false;
    if options.retention_days > 0 {
        let dropped: i64 = tx
            .query_one(
                &format!(
                    "SELECT count(*) FROM drop_chunks({table}, \
                     older_than => now() - INTERVAL '{} days')",
                    options.retention_days
                ),
                &[],
            )
            .await
            .context("failed to drop the old chunks")?
            .get(0);
        removed = dropped > 0;
    }
    if options.compress_after_days > 0 {
        tx.execute(
            &format!(
                "SELECT count(compress_chunk(c, if_not_compressed => true)) \
                 FROM show_chunks({table}, older_than => now() - INTERVAL '{} days') c",
                options.compress_after_days
            ),
            &[],
        )
        .await
        .context("failed to compress the old chunks")?;
    }
    Ok(removed)
}

/// Makes the partitions ahead, gives records of the default partition partitions of their
/// own, and, if `retain`, drops what is older than the retention. Returns whether records
/// went. (A hypertable's upkeep is only the scheduled one, `retain`: see [`chunk_upkeep`].)
pub(crate) async fn upkeep(
    tx: &Transaction<'_>,
    c: &Collection,
    retain: bool,
) -> anyhow::Result<bool> {
    let Some(options) = &c.time_series else {
        return Ok(false);
    };
    if options.engine == Engine::Timescaledb {
        // (TimescaleDB makes chunks as records come: a restore has nothing to move)
        return if retain {
            chunk_upkeep(tx, c, options).await
        } else {
            Ok(false)
        };
    }
    let interval = options.interval;
    // moving a record between partitions, or dropping it for its age, is no change to tell of
    // (the settings are put back as they were after)
    let was = tx
        .query_one(
            "SELECT coalesce(current_setting('slonbase.realtime', true), ''),
                    coalesce(current_setting('slonbase.history', true), '')",
            &[],
        )
        .await?;
    let (realtime, history): (String, String) = (was.get(0), was.get(1));
    tx.batch_execute("SET LOCAL slonbase.realtime = off; SET LOCAL slonbase.history = off")
        .await?;
    let table = table_ref(&c.name);
    let time = quote_ident(&options.field);
    let default = default_partition(c);
    let prefix = prefix(c);
    let have: std::collections::BTreeSet<NaiveDate> = tx
        .query(
            "SELECT p.relname::text FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhrelid
             WHERE i.inhparent = to_regclass($1)",
            &[&table],
        )
        .await?
        .iter()
        .filter_map(|row| {
            let name: String = row.get(0);
            NaiveDate::parse_from_str(name.strip_prefix(&prefix)?, "%Y%m%d").ok()
        })
        .collect();

    let now = Utc::now();
    // records before this are past the retention
    let cutoff = (retain && options.retention_days > 0)
        .then(|| now - chrono::Duration::days(options.retention_days.into()));
    let expired = |start: NaiveDate| {
        cutoff.is_some_and(|cutoff| {
            interval
                .next(start)
                .and_hms_opt(0, 0, 0)
                .is_some_and(|end| end.and_utc() <= cutoff)
        })
    };
    let mut removed = false;
    for start in have.iter().copied().filter(|s| expired(*s)) {
        tx.batch_execute(&format!("DROP TABLE {}", partition_ref(c, start)))
            .await?;
        removed = true;
    }
    if let Some(cutoff) = cutoff {
        removed |= tx
            .execute(
                &format!("DELETE FROM {default} WHERE {time} < $1"),
                &[&cutoff],
            )
            .await?
            > 0;
    }

    let unit = interval.unit();
    let strays = tx
        .query(
            &format!(
                "SELECT DISTINCT date_trunc('{unit}', {time} AT TIME ZONE 'UTC')::date
                 FROM {default} ORDER BY 1 DESC LIMIT {ADOPTED_PER_RUN}"
            ),
            &[],
        )
        .await?;
    let mut wanted: std::collections::BTreeSet<NaiveDate> =
        upcoming(interval, now).into_iter().collect();
    wanted.extend(strays.iter().map(|row| row.get::<_, NaiveDate>(0)));

    let columns: Vec<String> = c
        .fields
        .iter()
        .filter(|f| f.generated.is_empty())
        .map(|f| quote_ident(&f.name))
        .chain(["_seq".to_string()])
        .collect();
    let columns = columns.join(", ");
    for start in wanted
        .into_iter()
        .filter(|s| !have.contains(s) && !expired(*s))
    {
        // made on its own, filled from the default partition, then attached: PostgreSQL
        // refuses a partition the default one holds records for. The records move in one
        // statement, so that one written meanwhile is either moved or stays in the default
        // partition, where it makes the attach fail (and the run is tried again)
        let partition = partition_ref(c, start);
        let (from, to) = (bound(start), bound(interval.next(start)));
        let range = format!("{time} >= {from} AND {time} < {to}");
        tx.batch_execute(&format!(
            "CREATE TABLE {partition} (LIKE {table} INCLUDING DEFAULTS INCLUDING CONSTRAINTS \
             INCLUDING GENERATED);
             WITH moved AS (DELETE FROM {default} WHERE {range} RETURNING {columns})
             INSERT INTO {partition} ({columns}) SELECT {columns} FROM moved;
             ALTER TABLE {table} ATTACH PARTITION {partition} FOR VALUES FROM ({from}) TO ({to})"
        ))
        .await
        .with_context(|| format!("failed to make the partition from {start}"))?;
    }
    tx.execute(
        "SELECT set_config('slonbase.realtime', $1, true), set_config('slonbase.history', $2, true)",
        &[&realtime, &history],
    )
    .await?;
    Ok(removed)
}

/// Runs a collection's upkeep in a transaction of its own.
pub async fn maintain(core: &Core, id: &str) -> anyhow::Result<()> {
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    // no collection change meanwhile, here or on another instance
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&crate::migrations::SCHEMA_LOCK_KEY],
    )
    .await?;
    let registry = super::store::load_with(&tx, core.secrets_key()).await?;
    let Some(c) = registry.by_id(id) else {
        return Ok(());
    };
    let removed = upkeep(&tx, c, true).await?;
    tx.commit().await?;
    // (no event tells the other instances: their list totals are told to go stale)
    if removed {
        core.data_changed_everywhere(&client).await;
    }
    Ok(())
}

/// Queues the upkeep of every time-series collection, once an hour.
pub async fn run_scheduled(core: &Arc<Core>) {
    let hour = Utc::now().format("%Y-%m-%dT%H").to_string();
    let ids: Vec<String> = core
        .registry()
        .all()
        .iter()
        .filter(|c| c.time_series.is_some())
        .map(|c| c.id.clone())
        .collect();
    for id in ids {
        let queued = crate::queue::enqueue(
            core,
            crate::queue::NewJob {
                kind: QUEUE_KIND,
                reference: &id,
                payload: json!({}),
                dedupe: Some(&format!("timeseries:{id}:{hour}")),
                max_attempts: 3,
            },
        )
        .await;
        if let Err(err) = queued {
            tracing::warn!(collection = %id, error = %format!("{err:#}"), "failed to schedule partition upkeep");
        }
    }
}

pub(crate) fn register_jobs(handlers: &mut crate::queue::Handlers) {
    handlers.register(QUEUE_KIND, |core, job| async move {
        maintain(&core, &job.reference).await.map_err(|err| {
            tracing::error!(collection = %job.reference, error = %format!("{err:#}"), "partition upkeep failed");
            crate::services::Failure::transient(format!("{err:#}"))
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn periods() {
        // (a Sunday: weeks start on Mondays)
        let d = day("2026-03-01");
        assert_eq!(Interval::Day.start_of(d), d);
        assert_eq!(Interval::Week.start_of(d), day("2026-02-23"));
        assert_eq!(Interval::Month.start_of(day("2026-03-31")), d);
        assert_eq!(Interval::Month.next(day("2026-12-01")), day("2027-01-01"));
        assert_eq!(Interval::Week.next(day("2026-02-23")), day("2026-03-02"));
    }
}
