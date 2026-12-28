//! Resuming a stream. A client that subscribes with `lastEventId` gets as each event's `id` the
//! position to go on from, and when it connects again and hands one back, the events committed
//! since that it wasn't sent, rules checked as for a new event.
//!
//! A position is two snapshots and an event: the client had what was visible in `from`, and
//! what is visible in `to` up to the event's id (events are read a snapshot at a time, and sent
//! in the order of their ids). Snapshots say which transactions had committed, so nothing is
//! skipped however transactions overlap; an event may be sent a second time.
//!
//! Snapshots only mean something in the database they were taken in, so a position says which
//! (see [`server`]), and is not taken for longer than events are kept.

use serde::{Deserialize, Serialize};

use crate::auth::RequestAuth;
use crate::core::Core;
use crate::sealed::Sealer;

/// Events of the subscribed collections that are sent again, at most.
const MAX_EVENTS: i64 = 200;
/// And messages (a subscription each) made of them: well within what waits for a client.
pub(super) const MAX_MESSAGES: usize = super::CLIENT_BUFFER / 2;
/// And their size: well within it too.
pub(super) const MAX_BYTES: usize = super::CLIENT_BUFFER_BYTES / 4;

const PURPOSE: &str = "slonbase realtime position v1";

/// A position is sealed with the key of the hour it was made in: a busy server makes far too
/// many for one key, whose random nonces would in time repeat.
const KEY_SECONDS: i64 = 3600;

fn sealer(secret: &[u8], hour: i64) -> anyhow::Result<Sealer> {
    Sealer::new(secret, &format!("{PURPOSE} {hour}"))
}

/// See the module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Position {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) event: i64,
}

impl Position {
    /// Having had everything committed by `snapshot`.
    pub(super) fn at(snapshot: &str) -> Self {
        Self {
            from: snapshot.into(),
            to: snapshot.into(),
            event: 0,
        }
    }
}

/// A snapshot, and the database it was taken in.
#[derive(Debug, Clone, Default)]
pub(super) struct Taken {
    pub(super) snapshot: String,
    pub(super) database: Database,
}

/// What a position's `id` seals.
#[derive(Serialize, Deserialize)]
pub(super) struct Sealed {
    at: Position,
    /// The server and timeline (see [`server`]).
    server: String,
    /// When, in seconds since 1970.
    issued: i64,
}

impl Sealed {
    /// The position, if it was made on this server not too long ago.
    fn usable(self, server: &str, now: i64) -> Option<Position> {
        let age = now.saturating_sub(self.issued);
        let here = !server.is_empty() && self.server == server;
        (here && age <= crate::scheduler::EVENT_RETENTION_SECS).then_some(self.at)
    }
}

/// The database something was read from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Database {
    /// What any connection may ask, read by the statement that reads a snapshot (see [`ORIGIN`]).
    pub(super) origin: String,
    /// What positions are bound to, empty when it isn't known (see [`server`]).
    pub(super) server: String,
}

/// An expression for a text that changes when the database becomes another one: after a restart
/// or a failover, or when a dump was loaded back. (Transaction ids may be used again then, so
/// what a snapshot of the one says isn't true of the other.)
///
/// The server also recovers from the crash of one of its processes, which can take back
/// transactions like a restart, and keeps its start time. It then starts its statistics again,
/// as nothing else does unless asked to, and any role may read since when they are.
pub(super) const ORIGIN: &str = "concat_ws('/', extract(epoch FROM pg_postmaster_start_time()),
    extract(epoch FROM (SELECT stats_reset FROM pg_stat_wal)),
    (SELECT oid FROM pg_database WHERE datname = current_database()),
    to_regclass('_slonbase.events')::oid)";

/// Which database a connection is to, for positions. After a recovery to an earlier time, or a
/// failover, transaction ids are used again: on a new timeline, or (a recovery made twice) after
/// a new start of the server. A dump loaded back keeps both, but makes another events table.
/// Empty when the database doesn't say: no position is taken then, as nothing says where it is
/// from.
pub(super) async fn server(client: &tokio_postgres::Client) -> String {
    client
        .query_one(
            &format!(
                "SELECT (SELECT system_identifier FROM pg_control_system())::text
                        || '/' || left(pg_walfile_name(pg_current_wal_lsn()), 8)
                        || '/' || {ORIGIN}"
            ),
            &[],
        )
        .await
        .map(|row| row.get(0))
        .inspect_err(|err| tracing::debug!(error = %err, "the database's timeline can't be read"))
        .unwrap_or_default()
}

/// Whom a position is for: it is only taken from the account (or guest) it was given to.
pub(super) fn context(auth: &RequestAuth) -> Vec<u8> {
    let account = auth.any_record();
    format!(
        "{}\0{}\0{}",
        auth.is_superuser(),
        account.map_or("", |r| r.collection.id.as_str()),
        account.map_or("", |r| r.id()),
    )
    .into_bytes()
}

/// The `id` that stands for a position in the database `server`: the one its snapshots were read
/// from, which needn't be the one there is by now.
pub(super) fn seal(
    core: &Core,
    auth: &RequestAuth,
    position: &Position,
    server: &str,
) -> Option<String> {
    let sealed = Sealed {
        at: position.clone(),
        server: server.to_string(),
        issued: chrono::Utc::now().timestamp(),
    };
    sealer(&core.auth_secret(), sealed.issued / KEY_SECONDS)
        .and_then(|sealer| sealer.seal(&sealed, &context(auth)))
        .inspect_err(|err| tracing::error!(error = %format!("{err:#}"), "no realtime position"))
        .ok()
}

/// What an `id` seals, when it was given to this caller; [`Sealed::of`] says whether it can
/// still be used.
pub(super) fn unseal(core: &Core, auth: &RequestAuth, raw: &str) -> Option<Sealed> {
    let secret = core.auth_secret();
    let hour = chrono::Utc::now().timestamp() / KEY_SECONDS;
    // (no position is taken for longer than an hour, see `Sealed::usable`)
    [hour, hour - 1]
        .into_iter()
        .find_map(|hour| sealer(&secret, hour).ok()?.open(raw, &context(auth)))
}

impl Sealed {
    /// The position, if it was made in the database `server` not too long ago.
    pub(super) fn of(self, server: &str) -> Option<Position> {
        self.usable(server, chrono::Utc::now().timestamp())
    }
}

/// The events of `collections` committed by `now` (in the database `now` says) that a client at
/// `since` wasn't sent, in order; `None` when that isn't certainly all of them, or they are too
/// many.
pub(super) async fn missed(
    core: &Core,
    since: &Position,
    now: &Taken,
    collections: &[String],
    published: &[String],
) -> anyhow::Result<Option<Vec<tokio_postgres::Row>>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    // (asked of this connection: another may be to a server that was there before)
    if server(&client).await != now.database.server {
        return Ok(None);
    }
    let Position { from, to, event } = since;
    // (as in `events_since`, two index lookups for what `from` hadn't seen)
    let rows = client
        .query(
            "SELECT id, collection_id, action, record, xid::text FROM (
                 SELECT * FROM _slonbase.events
                 WHERE xid >= pg_snapshot_xmax($2::text::pg_snapshot)
                 UNION ALL
                 SELECT * FROM _slonbase.events
                 WHERE xid = ANY(ARRAY(SELECT pg_snapshot_xip($2::text::pg_snapshot)))
             ) e
             WHERE collection_id = ANY($1)
               AND (collection_id <> $7 OR record->>'topic' = ANY($8))
               AND NOT (id <= $4 AND pg_visible_in_snapshot(xid, $3::text::pg_snapshot))
               AND pg_visible_in_snapshot(xid, $5::text::pg_snapshot)
             ORDER BY id LIMIT $6",
            &[
                &collections,
                from,
                to,
                event,
                &now.snapshot,
                &(MAX_EVENTS + 1),
                &crate::topics::EVENTS_COLLECTION,
                &published,
            ],
        )
        .await?;
    // (looked at after the events were read, so that any removed before is accounted for; and the
    // database once more, as a pooler can go on to another server between two statements)
    let complete: bool = client
        .query_one(
            &format!(
                "SELECT h.pruned < pg_snapshot_xmin($1::text::pg_snapshot)
                    AND pg_snapshot_xmax($1::text::pg_snapshot)
                        <= pg_snapshot_xmax(pg_current_snapshot())
                    AND {ORIGIN} = $2
                 FROM _slonbase.event_horizon h"
            ),
            &[from, &now.database.origin],
        )
        .await?
        .get(0);
    Ok((complete && rows.len() as i64 <= MAX_EVENTS).then_some(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_is_of_one_server_and_not_for_long() {
        let sealed = |issued| Sealed {
            at: Position::at("1:1:"),
            server: "a/00000001".into(),
            issued,
        };
        let retention = crate::scheduler::EVENT_RETENTION_SECS;
        assert!(sealed(100).usable("a/00000001", 100 + retention).is_some());
        assert!(sealed(100).usable("a/00000001", 101 + retention).is_none());
        // a server that does not say which it is
        let unknown = Sealed {
            server: String::new(),
            ..sealed(100)
        };
        assert!(unknown.usable("", 100).is_none());
        // another timeline, as after a recovery or a failover
        assert!(sealed(100).usable("a/00000002", 100).is_none());
    }
}
