//! System schema migrations.
//!
//! All pending migrations run in a single transaction guarded by a transaction-level
//! advisory lock, so several instances starting at once apply them exactly once and a
//! failure leaves the database untouched.

use anyhow::{Context, Result};
use deadpool_postgres::Pool;

use crate::db::describe_pool_error;

/// The database was migrated by a newer slonbase: waiting doesn't change it.
#[derive(Debug, thiserror::Error)]
#[error(
    "the database schema (version {newer}) is newer than this slonbase build supports (version \
     {latest_known}); upgrade slonbase"
)]
pub struct NewerSchema {
    newer: i32,
    latest_known: i32,
}

#[cfg(test)]
impl NewerSchema {
    pub(crate) fn for_test(newer: i32, latest_known: i32) -> Self {
        Self {
            newer,
            latest_known,
        }
    }
}

/// Advisory lock key for schema changes ("slonbase" in ASCII).
pub const SCHEMA_LOCK_KEY: i64 = 0x736c_6f6e_6261_7365;

pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: include_str!("../migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "collections",
        sql: include_str!("../migrations/0002_collections.sql"),
    },
    Migration {
        version: 3,
        name: "events",
        sql: include_str!("../migrations/0003_events.sql"),
    },
    Migration {
        version: 4,
        name: "auth_methods",
        sql: include_str!("../migrations/0004_auth_methods.sql"),
    },
    Migration {
        version: 5,
        name: "logs",
        sql: include_str!("../migrations/0005_logs.sql"),
    },
    Migration {
        version: 6,
        name: "auth_origins",
        sql: include_str!("../migrations/0006_auth_origins.sql"),
    },
    Migration {
        version: 7,
        name: "projects",
        sql: include_str!("../migrations/0007_projects.sql"),
    },
    Migration {
        version: 8,
        name: "project_roles",
        sql: include_str!("../migrations/0008_project_roles.sql"),
    },
    Migration {
        version: 9,
        name: "app_migrations",
        sql: include_str!("../migrations/0009_app_migrations.sql"),
    },
    Migration {
        version: 10,
        name: "realtime_triggers",
        sql: include_str!("../migrations/0010_realtime_triggers.sql"),
    },
    Migration {
        version: 11,
        name: "instances",
        sql: include_str!("../migrations/0011_instances.sql"),
    },
    Migration {
        version: 12,
        name: "strftime",
        sql: include_str!("../migrations/0012_strftime.sql"),
    },
    Migration {
        version: 13,
        name: "oauth2_names",
        sql: include_str!("../migrations/0013_oauth2_names.sql"),
    },
    Migration {
        version: 14,
        name: "mail_sent",
        sql: include_str!("../migrations/0014_mail_sent.sql"),
    },
    Migration {
        version: 15,
        name: "realtime_snapshots",
        sql: include_str!("../migrations/0015_realtime_snapshots.sql"),
    },
    Migration {
        version: 16,
        name: "project_servers",
        sql: include_str!("../migrations/0016_project_servers.sql"),
    },
    Migration {
        version: 17,
        name: "assets",
        sql: include_str!("../migrations/0017_assets.sql"),
    },
    Migration {
        version: 18,
        name: "job_runs",
        sql: include_str!("../migrations/0018_job_runs.sql"),
    },
    Migration {
        version: 19,
        name: "lockout_default",
        sql: include_str!("../migrations/0019_lockout_default.sql"),
    },
    Migration {
        version: 20,
        name: "jobs",
        sql: include_str!("../migrations/0020_jobs.sql"),
    },
    Migration {
        version: 21,
        name: "job_runs_queue",
        sql: include_str!("../migrations/0021_job_runs_queue.sql"),
    },
    Migration {
        version: 22,
        name: "job_run_state",
        sql: include_str!("../migrations/0022_job_run_state.sql"),
    },
    Migration {
        version: 23,
        name: "event_triggers",
        sql: include_str!("../migrations/0023_event_triggers.sql"),
    },
    Migration {
        version: 24,
        name: "event_trigger_inserts",
        sql: include_str!("../migrations/0024_event_trigger_inserts.sql"),
    },
    Migration {
        version: 25,
        name: "instance_info",
        sql: include_str!("../migrations/0025_instance_info.sql"),
    },
    Migration {
        version: 26,
        name: "secret_updates_quiet",
        sql: include_str!("../migrations/0026_secret_updates_quiet.sql"),
    },
    Migration {
        version: 27,
        name: "cleanup_indexes",
        sql: include_str!("../migrations/0027_cleanup_indexes.sql"),
    },
    Migration {
        version: 28,
        name: "record_change_old_once",
        sql: include_str!("../migrations/0028_record_change_old_once.sql"),
    },
    Migration {
        version: 29,
        name: "record_change_decimals",
        sql: include_str!("../migrations/0029_record_change_decimals.sql"),
    },
    Migration {
        version: 30,
        name: "record_history",
        sql: include_str!("../migrations/0030_record_history.sql"),
    },
    Migration {
        version: 31,
        name: "publish",
        sql: include_str!("../migrations/0031_publish.sql"),
    },
    Migration {
        version: 32,
        name: "time_series",
        sql: include_str!("../migrations/0032_time_series.sql"),
    },
    Migration {
        version: 33,
        name: "record_change_vectors",
        sql: include_str!("../migrations/0033_record_change_vectors.sql"),
    },
    Migration {
        version: 34,
        name: "record_change_geographies",
        sql: include_str!("../migrations/0034_record_change_geographies.sql"),
    },
    Migration {
        version: 35,
        name: "file_removals",
        sql: include_str!("../migrations/0035_file_removals.sql"),
    },
    Migration {
        version: 36,
        name: "email_folding",
        sql: include_str!("../migrations/0036_email_folding.sql"),
    },
    Migration {
        version: 37,
        name: "otp_callers",
        sql: include_str!("../migrations/0037_otp_callers.sql"),
    },
    Migration {
        version: 38,
        name: "window_ends",
        sql: include_str!("../migrations/0038_window_ends.sql"),
    },
    Migration {
        version: 39,
        name: "event_horizon",
        sql: include_str!("../migrations/0039_event_horizon.sql"),
    },
];

/// Applies all pending migrations and returns the versions that were applied.
pub async fn run(pool: &Pool) -> Result<Vec<i32>> {
    run_list(pool, MIGRATIONS).await
}

async fn run_list(pool: &Pool, migrations: &[Migration]) -> Result<Vec<i32>> {
    let mut client = pool.get().await.map_err(describe_pool_error)?;
    let tx = client.transaction().await?;
    // a migration may rewrite a large table
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;

    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK_KEY])
        .await?;
    tx.batch_execute(
        "CREATE SCHEMA IF NOT EXISTS _slonbase;
         CREATE TABLE IF NOT EXISTS _slonbase.migrations (
             version    INT PRIMARY KEY,
             name       TEXT NOT NULL,
             applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
         );",
    )
    .await?;

    let applied: Vec<i32> = tx
        .query("SELECT version FROM _slonbase.migrations", &[])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();

    // refuse to run against a database migrated by a newer slonbase,
    // its schema may be incompatible with this binary
    let latest_known = migrations.iter().map(|m| m.version).max().unwrap_or(0);
    if let Some(newer) = applied.iter().copied().filter(|v| *v > latest_known).max() {
        return Err(NewerSchema {
            newer,
            latest_known,
        }
        .into());
    }

    let mut newly_applied = Vec::new();
    for m in migrations.iter().filter(|m| !applied.contains(&m.version)) {
        tx.batch_execute(m.sql)
            .await
            .with_context(|| format!("migration {} ({}) failed", m.version, m.name))?;
        tx.execute(
            "INSERT INTO _slonbase.migrations (version, name) VALUES ($1, $2)",
            &[&m.version, &m.name],
        )
        .await?;
        newly_applied.push(m.version);
    }

    tx.commit().await?;
    Ok(newly_applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_unique_and_ascending() {
        let versions: Vec<i32> = MIGRATIONS.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(versions, sorted);
    }
}
