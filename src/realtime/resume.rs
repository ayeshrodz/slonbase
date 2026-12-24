//! Resuming a stream. A client that subscribes with `lastEventId` gets as each event's `id` the
//! position to go on from, and when it connects again and hands one back, the events committed
//! since that it wasn't sent, rules checked as for a new event.
//!
//! A position is two snapshots and an event: the client had what was visible in `from`, and
//! what is visible in `to` up to the event's id (events are read a snapshot at a time, and sent
//! in the order of their ids). Snapshots say which transactions had committed, so nothing is
//! skipped however transactions overlap; an event may be sent a second time.

use serde::{Deserialize, Serialize};

use crate::auth::RequestAuth;
use crate::core::Core;
use crate::sealed::Sealer;

/// Events of the subscribed collections that are sent again, at most.
pub(super) const MAX_EVENTS: i64 = 200;
/// And messages (a subscription each) made of them: well within what waits for a client.
pub(super) const MAX_MESSAGES: usize = super::CLIENT_BUFFER / 2;

const PURPOSE: &str = "slonbase realtime position v1";

/// `from`, `to` and the event (see the module).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Position(pub(super) String, pub(super) String, pub(super) i64);

impl Position {
    /// Having had everything committed by `snapshot`.
    pub(super) fn at(snapshot: &str) -> Self {
        Self(snapshot.into(), snapshot.into(), 0)
    }
}

/// Whom a position is for: it is only taken from the account (or guest) it was given to.
fn context(auth: &RequestAuth) -> Vec<u8> {
    let account = auth.any_record();
    format!(
        "{}\0{}\0{}",
        auth.is_superuser(),
        account.map_or("", |r| r.collection.id.as_str()),
        account.map_or("", |r| r.id()),
    )
    .into_bytes()
}

/// The `id` that stands for a position.
pub(super) fn seal(core: &Core, auth: &RequestAuth, position: &Position) -> Option<String> {
    Sealer::new(&core.auth_secret(), PURPOSE)
        .and_then(|sealer| sealer.seal(position, &context(auth)))
        .inspect_err(|err| tracing::error!(error = %format!("{err:#}"), "no realtime position"))
        .ok()
}

pub(super) fn open(core: &Core, auth: &RequestAuth, raw: &str) -> Option<Position> {
    Sealer::new(&core.auth_secret(), PURPOSE)
        .ok()?
        .open(raw, &context(auth))
}

/// The events of `collections` committed by `now` that a client at `since` wasn't sent, in
/// order; `None` when that isn't certainly all of them, or they are too many.
pub(super) async fn missed(
    core: &Core,
    since: &Position,
    now: &str,
    collections: &[String],
) -> anyhow::Result<Option<Vec<tokio_postgres::Row>>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let Position(from, to, event) = since;
    // (as in `events_since`, two index lookups for what `from` hadn't seen)
    let rows = client
        .query(
            "SELECT id, collection_id, action, record, xid::text FROM _slonbase.events
             WHERE collection_id = ANY($1)
               AND (xid >= pg_snapshot_xmax($2::text::pg_snapshot)
                    OR xid = ANY(ARRAY(SELECT pg_snapshot_xip($2::text::pg_snapshot))))
               AND NOT (id <= $4 AND pg_visible_in_snapshot(xid, $3::text::pg_snapshot))
               AND pg_visible_in_snapshot(xid, $5::text::pg_snapshot)
             ORDER BY id LIMIT $6",
            &[&collections, from, to, event, &now, &(MAX_EVENTS + 1)],
        )
        .await?;
    // (looked at after the events were read, so that any removed before is accounted for; a
    // position from past the database's present is one from before it was rewound)
    let complete: bool = client
        .query_one(
            "SELECT h.pruned < pg_snapshot_xmin($1::text::pg_snapshot)
                AND pg_snapshot_xmax($1::text::pg_snapshot)
                    <= pg_snapshot_xmax(pg_current_snapshot())
             FROM _slonbase.event_horizon h",
            &[from],
        )
        .await?
        .get(0);
    Ok((complete && rows.len() as i64 <= MAX_EVENTS).then_some(rows))
}
