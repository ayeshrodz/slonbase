//! Time-series collections: the table is partitioned by ranges of a date field, so that old
//! records go by dropping a partition. Partitions are made ahead of time; a default partition
//! takes what none covers, until upkeep gives it one of its own.

use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use deadpool_postgres::Transaction;
use serde_json::json;

use super::model::{Collection, Interval, TimeSeriesOptions};
use super::schema::table_ref;
use crate::core::Core;
use crate::filter::quote_ident;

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

/// The statements after the partitioned table is made.
pub fn partitions(c: &Collection, options: &TimeSeriesOptions) -> Vec<String> {
    let table = table_ref(&c.name);
    let time = quote_ident(&options.field);
    let mut statements = vec![
        format!("ALTER SEQUENCE {} OWNED BY {table}._seq", sequence_ref(c)),
        format!(
            "CREATE TABLE {} PARTITION OF {table} DEFAULT",
            default_partition(c)
        ),
    ];
    statements.extend(
        upcoming(options.interval, Utc::now())
            .into_iter()
            .map(|start| partition_of(c, options.interval, start)),
    );
    // (to the millisecond, which is what the API reads and writes back)
    statements.push(format!(
        "CREATE TRIGGER _slonbase_time BEFORE UPDATE ON {table} FOR EACH ROW \
         WHEN (date_trunc('milliseconds', OLD.{time}) IS DISTINCT FROM \
         date_trunc('milliseconds', NEW.{time})) EXECUTE FUNCTION _slonbase.time_fixed()"
    ));
    statements
}

/// Makes the partitions ahead, gives records of the default partition partitions of their
/// own, and, if `retain`, drops what is older than the retention. Returns whether records
/// went.
pub(crate) async fn upkeep(
    tx: &Transaction<'_>,
    c: &Collection,
    retain: bool,
) -> anyhow::Result<bool> {
    let Some(options) = &c.time_series else {
        return Ok(false);
    };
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
