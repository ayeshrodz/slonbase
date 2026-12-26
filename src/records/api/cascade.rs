//! Deleting a record together with what refers to it: cascade deletes, references dropped
//! from relation fields, and relation minimums (`required`, `minSelect`) that block the delete.

use std::collections::BTreeSet;

use futures_util::TryStreamExt;

use super::*;
use crate::collections::model::{Field, RelationOptions};
use crate::collections::time_series;
use crate::records::spool::ChangeSpool;
use crate::records::store::row_values_at;

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One delete (or truncate) as it walks the records it removes: started by [`DeleteWalk::start`],
/// passed through [`delete_with_references`], and ended by [`DeleteWalk::finish`].
pub(super) struct DeleteWalk {
    /// What the delete's cascades remove, by collection id (empty when no relation is left for them).
    removed: HashMap<String, HashSet<String>>,
    /// The ids dropped from a relation (collection id, field name) whose records the cascades
    /// remove: what is left of those references when the walk is done is cleared then.
    deferred: BTreeMap<(String, String), BTreeSet<String>>,
    /// The records deleted (collection id, record id), each walked once.
    pub(super) visited: HashSet<(String, String)>,
    /// The changes made, for the hooks and realtime once the transaction commits.
    pub(super) changes: Kept,
}

/// What of a walk's changes some hook reads, with enough of the rest to tell the realtime
/// which collections were written to. A change nobody reads is never built: a walk over many
/// records holds only what is going to be delivered.
pub(super) struct Kept {
    hooks: Arc<crate::hooks::Hooks>,
    /// Whether the after-error hooks read changes too (a delete that may fail and report what
    /// it undid) or only the after-success ones (a truncate reports nothing when it fails).
    errors_too: bool,
    kept: Vec<Change>,
    /// Where the changes go instead, when there may be too many to hold (see
    /// [`Kept::spooled`]).
    spool: Option<ChangeSpool>,
    /// The collections (ids) a change was made in, whether kept or not.
    touched: BTreeSet<String>,
    /// A record of an auth collection was deleted: its OAuth2 links went with it.
    auth_deleted: bool,
}

fn spool_error(e: std::io::Error) -> ApiError {
    ApiError::internal(
        anyhow::Error::new(e)
            .context("failed to keep the deleted records for the after-success hooks"),
    )
}

impl Kept {
    /// Keeps the changes the after-success hooks read, and those of the after-error hooks when
    /// `errors_too`.
    pub(super) fn new(core: &Core, errors_too: bool) -> Self {
        Self {
            hooks: core.hooks.clone(),
            errors_too,
            kept: Vec::new(),
            spool: None,
            touched: BTreeSet::new(),
            auth_deleted: false,
        }
    }

    /// Keeps the changes of a delete of one record: in a [`ChangeSpool`] as for a truncate (its
    /// cascade may delete more records than fit in memory), unless an after-error hook for
    /// updates or deletes is registered. That hook is given what the delete undid, from memory:
    /// the changes are held there then, as [`Kept::new`] does.
    pub(super) fn for_delete(core: &Core) -> Self {
        let hooks = &core.hooks;
        let errors_read = [Action::Update, Action::Delete]
            .into_iter()
            .any(|action| hooks.error_hook(action).has_any_handlers());
        if errors_read {
            Self::new(core, true)
        } else {
            Self::spooled(core)
        }
    }

    /// Keeps the changes the after-success hooks read in a [`ChangeSpool`] in the backups
    /// directory, for a delete that may remove more records than fit in memory.
    pub(super) fn spooled(core: &Core) -> Self {
        Self {
            spool: Some(ChangeSpool::new(core.backups_dir.clone())),
            ..Self::new(core, false)
        }
    }

    /// Notes a change in `c`; `values` builds its record, and runs only if a hook reads it.
    async fn record(
        &mut self,
        c: &Arc<Collection>,
        action: Action,
        values: impl FnOnce() -> Result<Values, tokio_postgres::Error>,
    ) -> Result<(), ApiError> {
        self.note(c, action, None, values).await
    }

    /// [`Kept::record`] for an update, with the record as it was (where a hook sees it).
    async fn record_update(
        &mut self,
        c: &Arc<Collection>,
        original: Option<Values>,
        values: impl FnOnce() -> Result<Values, tokio_postgres::Error>,
    ) -> Result<(), ApiError> {
        self.note(c, Action::Update, original, values).await
    }

    async fn note(
        &mut self,
        c: &Arc<Collection>,
        action: Action,
        original: Option<Values>,
        values: impl FnOnce() -> Result<Values, tokio_postgres::Error>,
    ) -> Result<(), ApiError> {
        self.touched.insert(c.id.clone());
        self.auth_deleted |= action == Action::Delete && c.is_auth();
        let read = self.hooks.after_hook(action).has_handlers(Some(c))
            || (self.errors_too && self.hooks.error_hook(action).has_handlers(Some(c)));
        if !read {
            return Ok(());
        }
        let change = Change {
            collection: c.clone(),
            action,
            values: values()?,
            original,
        };
        match &mut self.spool {
            Some(spool) => spool.push(change).await.map_err(spool_error)?,
            None => self.kept.push(change),
        }
        Ok(())
    }

    /// Confirms that the spooled changes are on disk. Called before the transaction commits: a
    /// disk that can't take them fails the delete while it can still be rolled back.
    pub(super) async fn finish(&mut self) -> Result<(), ApiError> {
        if let Some(spool) = &mut self.spool {
            spool.finish().await.map_err(spool_error)?;
        }
        Ok(())
    }

    /// Hands what was noted to `ledger`: the changes the hooks read, and the collections
    /// written to (the others' cached totals and realtime events go all the same).
    pub(super) fn report(self, ledger: &mut Ledger) {
        for id in &self.touched {
            ledger.wrote_to(id);
        }
        if self.auth_deleted {
            ledger.wrote_to(crate::collections::system::EXTERNAL_AUTHS_COLLECTION_ID);
        }
        let mut kept = self.kept;
        ledger.changed_all(&mut kept);
        if let Some(spool) = self.spool.filter(|s| s.len() > 0) {
            ledger.changed_spooled(spool);
        }
    }
}

/// Whether the records of `c` can be deleted all at once, by one statement: no hook sees their
/// deletes, and no relation refers to the collection (no cascade to follow, reference to drop
/// or minimum to judge). Their changes aren't kept: nothing would read them.
pub(super) fn deleted_in_bulk(core: &Core, registry: &Registry, c: &Collection) -> bool {
    !core.hooks.see_deletes(c) && registry.references_to(&c.id).is_empty()
}

/// Deletes in one statement the records of `c` that `condition` (with `params`) selects, and
/// what they have outside the collection when it's an auth one. Returns their ids.
///
/// It runs without the statement limit: one statement does what many short ones did (one per
/// record, each with its realtime event), and is bounded by the records it deletes.
pub(super) async fn delete_in_bulk(
    tx: &Transaction<'_>,
    c: &Collection,
    condition: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<String>, ApiError> {
    let bound = crate::db::lift_statement_timeout(tx).await?;
    let deleted = delete_rows(tx, c, condition, params).await?;
    crate::db::restore_statement_timeout(tx, &bound).await?;
    Ok(deleted)
}

/// [`delete_in_bulk`] under whatever statement limit is in force.
async fn delete_rows(
    tx: &Transaction<'_>,
    c: &Collection,
    condition: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<String>, ApiError> {
    let deleted: Vec<String> = tx
        .query(
            &format!(
                "DELETE FROM {} WHERE {condition} RETURNING id",
                table_ref(&c.name)
            ),
            params,
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if c.is_auth() {
        delete_sign_in_data(tx, &c.id, &deleted).await?;
    }
    Ok(deleted)
}

/// Deletes what the records `ids` of the auth collection `collection_id` have outside it: their
/// OAuth2 links, one-time passwords, MFA and sign-in origins.
pub(super) async fn delete_sign_in_data(
    tx: &Transaction<'_>,
    collection_id: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    if ids.is_empty() {
        return Ok(());
    }
    tx.execute(
        &format!(
            r#"DELETE FROM {} WHERE "collectionRef" = $1 AND "recordRef" = ANY($2::text[])"#,
            crate::collections::system::EXTERNAL_AUTHS_TABLE
        ),
        &[&collection_id, &ids],
    )
    .await?;
    for table in ["otps", "mfas", "auth_origins"] {
        tx.execute(
            &format!(
                "DELETE FROM _slonbase.{table} WHERE collection_id = $1 AND record_id = ANY($2::text[])"
            ),
            &[&collection_id, &ids],
        )
        .await?;
    }
    Ok(())
}

/// The error of a delete that a required relation, or one that needs a minimum number of records,
/// refuses.
fn blocked_error() -> ApiError {
    ApiError::bad_request(
        "Failed to delete record. Make sure that the record is not part of a required relation reference or one that needs a minimum number of records.",
    )
}

/// How many records a relation field needs: its `minSelect` for a multiple relation (at least
/// one when it is required), one for a required single relation.
fn needed(field: &Field, options: &RelationOptions) -> i64 {
    if field.is_multi() {
        options.min_select.max(usize::from(options.required)) as i64
    } else {
        i64::from(options.required)
    }
}

/// The condition that a record's relation `column` refers to the id in `param` (a `text`), or with
/// `many` to one of the ids in `param` (a `text[]`).
fn refers_to(field: &Field, column: &str, param: &str, many: bool) -> String {
    match (field.is_multi(), many) {
        (true, false) => format!("{column} ? {param}::text"),
        (true, true) => format!("{column} ?| {param}::text[]"),
        (false, false) => format!("{column} = {param}::text"),
        (false, true) => format!("{column} = ANY({param}::text[])"),
    }
}

/// Which of the records that refer to what is gone a [`clearing_update`] changes.
#[derive(Clone, Copy)]
enum Referring<'a> {
    All,
    Except(&'a [String]),
    /// Those [`lock_referring`] found and locked: found by their ids, without reading the table
    /// for the relation again.
    Locked(&'a [String]),
}

impl<'a> Referring<'a> {
    /// The ids in `$2`, when the statement has them.
    fn ids(self) -> Option<&'a [String]> {
        match self {
            Self::All => None,
            Self::Except(ids) | Self::Locked(ids) => Some(ids),
        }
    }

    fn condition(self) -> String {
        match self {
            Self::All => String::new(),
            Self::Except(_) => format!(" AND NOT ({ALIAS}.id = ANY($2::text[]))"),
            Self::Locked(_) => format!(" AND {ALIAS}.id = ANY($2::text[])"),
        }
    }
}

/// An UPDATE that drops the ids in `$1` from `field` of the records of `other` that refer to one
/// of them (those `referring` takes, with their ids in `$2`), and returns each record it changed, followed by
/// whether the record is now below the field's minimum, and with `before` by the record as it
/// was (`locked` for that read, which a compressed table can't be). An optional multiple relation may end up
/// empty; one that keeps some, but too few, is below it.
fn clearing_update(
    other: &Collection,
    field: &Field,
    options: &RelationOptions,
    referring: Referring<'_>,
    before: bool,
    locked: bool,
) -> String {
    let table = table_ref(&other.name);
    let column = quote_ident(&field.name);
    let needed = needed(field, options);
    let matches = refers_to(field, &format!("{ALIAS}.{column}"), "$1", true);
    let (set, short) = if field.is_multi() {
        let length = format!("jsonb_array_length({ALIAS}.{column})");
        let short = if needed == 0 {
            "false".to_string()
        } else if options.required {
            format!("COALESCE({length} < {needed}, false)")
        } else {
            format!("COALESCE({length} < {needed} AND {length} > 0, false)")
        };
        (format!("{ALIAS}.{column} - $1::text[]"), short)
    } else {
        ("''".to_string(), (needed > 0).to_string())
    };
    let among = referring.condition();
    // the records change, so their update dates say so
    let now = crate::datetime::format(&chrono::Utc::now());
    let dates: String = other
        .fields
        .iter()
        .filter(|f| matches!(&f.kind, FieldKind::Autodate(o) if o.on_update))
        .map(|f| format!(", {} = '{now}'", quote_ident(&f.name)))
        .collect();
    let other_fields = all_fields(other);
    let fields = select_list(&other_fields);
    if !before {
        return format!(
            "UPDATE {table} AS {ALIAS} SET {column} = {set}{dates} WHERE {matches}{among} RETURNING {fields}, {short}"
        );
    }
    // (a name with a space is no field's)
    let lock = if locked { " FOR NO KEY UPDATE" } else { "" };
    format!(
        "WITH _was AS (SELECT {ALIAS}.id AS \"was id\", {fields} FROM {table} AS {ALIAS} \
         WHERE {matches}{among}{lock}) \
         UPDATE {table} AS {ALIAS} SET {column} = {set}{dates} FROM _was \
         WHERE {ALIAS}.id = _was.\"was id\" AND {matches}{among} RETURNING {fields}, {short}, _was.*"
    )
}

/// Runs a [`clearing_update`]: each changed record goes into `changes`, and one left below its
/// minimum refuses the delete (the transaction, and so every change, is rolled back).
async fn clear_references(
    tx: &Transaction<'_>,
    other: &Arc<Collection>,
    field: &Field,
    options: &RelationOptions,
    gone_ids: &[String],
    referring: Referring<'_>,
    changes: &mut Kept,
) -> Result<(), ApiError> {
    // the records as they were are read only for the hooks that see them after the update, or
    // after it is undone
    let hooks = &changes.hooks;
    let before = hooks.after_hook(Action::Update).has_handlers(Some(other))
        || (changes.errors_too && hooks.error_hook(Action::Update).has_handlers(Some(other)));
    let locked = !time_series::compressed(other);
    let update = clearing_update(other, field, options, referring, before, locked);
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&gone_ids];
    let ids = referring.ids();
    if let Some(ids) = &ids {
        params.push(ids);
    }
    let other_fields = all_fields(other);
    let mut short = false;
    // (read as they arrive, so that the rows of a record many others refer to aren't held
    // together: each goes to the spool, or is dropped when no hook reads it)
    let rows = tx.query_raw(&update, params.iter().copied()).await?;
    futures_util::pin_mut!(rows);
    while let Some(row) = rows.try_next().await? {
        short |= row.get::<_, bool>(other_fields.len());
        // (after the record, whether it is short and the id the two were matched by)
        let was = before
            .then(|| row_values_at(&other_fields, &row, other_fields.len() + 2))
            .transpose()?;
        changes
            .record_update(other, was, || row_values(&other_fields, &row))
            .await?;
    }
    if short {
        return Err(blocked_error());
    }
    Ok(())
}

/// Locks, in the order of their ids, the records of `table` that `matches` (with the id in
/// `$1`), except those in `except`, and with `by_id` returns their ids.
async fn lock_referring(
    tx: &Transaction<'_>,
    table: &str,
    matches: &str,
    id: &str,
    except: &[String],
    lock: &str,
    by_id: bool,
) -> Result<Option<Vec<String>>, ApiError> {
    let sql = format!(
        "SELECT id FROM {table} WHERE {matches} AND NOT (id = ANY($2::text[])) ORDER BY id {lock}"
    );
    if !by_id {
        tx.execute(&sql, &[&id, &except]).await?;
        return Ok(None);
    }
    let rows = tx.query(&sql, &[&id, &except]).await?;
    Ok(Some(rows.iter().map(|row| row.get(0)).collect()))
}

/// Whether the records of `other` that refer to `c`, once locked, are all there are until the
/// delete commits: a new reference to a record of `c` waits for its delete (`lock_of_targets`),
/// unless `c` is a compressed time series, or an execute hook of `other` may set the relation
/// after it was checked. It speaks for writes through the records service: raw SQL takes no
/// such lock, and can leave a relation naming a record that is gone at any time.
fn all_locked(core: &Core, c: &Collection, other: &Collection) -> bool {
    !time_series::compressed(c)
        && !core
            .hooks
            .on_record_create_execute
            .has_handlers(Some(other))
        && !core
            .hooks
            .on_record_update_execute
            .has_handlers(Some(other))
}

/// Locks the record `id` of `c` for its delete, unless its `field` no longer refers to
/// `referred` (or it is gone).
async fn still_refers(
    tx: &Transaction<'_>,
    c: &Collection,
    field: &Field,
    id: &str,
    referred: &str,
) -> Result<bool, ApiError> {
    let matches = refers_to(field, &quote_ident(&field.name), "$2", false);
    if time_series::compressed(c) {
        let mut params = Params::default();
        let id = params.push(id.to_string());
        time_series::unpack(tx, c, "t", &format!("t.id = {id}"), &params).await?;
    }
    let locked = tx
        .query_opt(
            &format!(
                "SELECT 1 FROM {} WHERE id = $1::text AND {matches} FOR UPDATE",
                table_ref(&c.name)
            ),
            &[&id, &referred],
        )
        .await?;
    Ok(locked.is_some())
}

impl DeleteWalk {
    /// Once the walk is done, and so once every hook of the records that go has run: the
    /// references that were left because the record holding them goes are dropped from what is
    /// still there, with the minimums checked as anywhere else. Usually nothing is left. A record
    /// that another request moved out of the cascade meanwhile is: if it still needs a record
    /// the delete removed, the delete is refused; if it no longer refers to one, it is left alone.
    /// Nothing is locked ahead of the walk, so the hooks of the records that go (which may save
    /// the record they are about to delete) run as they always did.
    pub(super) async fn finish(
        &mut self,
        tx: &Transaction<'_>,
        registry: &Registry,
    ) -> Result<(), ApiError> {
        let deferred = std::mem::take(&mut self.deferred);
        for ((collection_id, field_name), removed) in deferred {
            let Some(other) = registry.by_id(&collection_id) else {
                continue;
            };
            let Some(field) = other.field(&field_name) else {
                continue;
            };
            let FieldKind::Relation(options) = &field.kind else {
                continue;
            };
            let removed: Vec<String> = removed.into_iter().collect();
            let all = Referring::All;
            clear_references(tx, other, field, options, &removed, all, &mut self.changes).await?;
        }
        Ok(())
    }

    fn removes(&self, collection_id: &str, id: &str) -> bool {
        self.removed
            .get(collection_id)
            .is_some_and(|ids| ids.contains(id))
    }

    fn removes_any(&self, collection_id: &str) -> bool {
        self.removed
            .get(collection_id)
            .is_some_and(|ids| !ids.is_empty())
    }

    /// Everything deleting the record `id` of `collection_id` (or, for a truncate, all of `ids`)
    /// removes by following the cascade relations alone, the records themselves included. The
    /// minimums of the other relations are judged against what is left after that, not against rows
    /// the walk below just hasn't reached yet. Stops at the cascade depth limit: the walk is the one
    /// that reports it. Nothing is read without cascade relations. Nothing is locked: a record
    /// that another request moves out of the cascade meanwhile is handled by [`DeleteWalk::finish`].
    pub(super) async fn start(
        tx: &Transaction<'_>,
        registry: &Registry,
        collection_id: &str,
        ids: &[String],
        changes: Kept,
    ) -> Result<Self, ApiError> {
        let walk = |removed| Self {
            removed,
            deferred: BTreeMap::new(),
            visited: HashSet::new(),
            changes,
        };
        // only a relation that doesn't cascade is left for the records that go (and it is only read
        // through the cascade relations, so a schema without them reads nothing here either)
        let any_reference = registry.all().iter().any(|c| {
            c.fields
                .iter()
                .any(|f| matches!(&f.kind, FieldKind::Relation(o) if !o.cascade_delete))
        });
        if !any_reference {
            return Ok(walk(HashMap::new()));
        }
        let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
        seen.entry(collection_id.to_string())
            .or_default()
            .extend(ids.iter().cloned());
        let mut frontier: BTreeMap<String, Vec<String>> =
            BTreeMap::from([(collection_id.to_string(), ids.to_vec())]);
        for _ in 0..=MAX_CASCADE_DEPTH {
            let mut next: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (from, from_ids) in &frontier {
                for (other, field_name) in registry.references_to(from) {
                    let Some(field) = other.field(&field_name) else {
                        continue;
                    };
                    let FieldKind::Relation(options) = &field.kind else {
                        continue;
                    };
                    if !options.cascade_delete {
                        continue;
                    }
                    let matches = refers_to(field, &quote_ident(&field.name), "$1", true);
                    let rows = tx
                        .query(
                            &format!("SELECT id FROM {} WHERE {matches}", table_ref(&other.name)),
                            &[from_ids],
                        )
                        .await?;
                    let known = seen.entry(other.id.clone()).or_default();
                    for row in rows {
                        let found: String = row.get(0);
                        if known.insert(found.clone()) {
                            next.entry(other.id.clone()).or_default().push(found);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(walk(seen))
    }
}

/// Deletes a record after handling the relation fields pointing to it: cascade-delete fields
/// delete the referring records (their hooks run first), and other fields drop the id. A record
/// left below a relation's minimum (`required`, `minSelect`) blocks the delete, unless the delete
/// removes that record too: its reference is left for [`DeleteWalk::finish`].
pub(super) fn delete_with_references<'b>(
    core: &'b Arc<Core>,
    tx: &'b Transaction<'_>,
    registry: &'b Registry,
    c: Arc<Collection>,
    id: String,
    depth: usize,
    walk: &'b mut DeleteWalk,
) -> BoxFuture<'b, Result<(), ApiError>> {
    Box::pin(async move {
        if !walk.visited.insert((c.id.clone(), id.clone())) {
            return Ok(());
        }
        if depth > MAX_CASCADE_DEPTH {
            return Err(ApiError::bad_request(
                "Failed to delete record: too many cascading deletes.",
            ));
        }
        // The relations to this record that delete their records go first, so that the hooks of
        // the records they remove run in the order they always did. (Which records go doesn't
        // depend on that order: the minimums are judged against `walk.removed`.)
        let mut references = registry.references_to(&c.id);
        references.sort_by_key(|(other, name)| {
            !matches!(
                other.field(name).map(|f| &f.kind),
                Some(FieldKind::Relation(o)) if o.cascade_delete
            )
        });
        for (other, field_name) in references {
            let Some(field) = other.field(&field_name) else {
                continue;
            };
            let FieldKind::Relation(options) = &field.kind else {
                continue;
            };
            let table = table_ref(&other.name);
            let column = quote_ident(&field.name);
            let matches = refers_to(field, &column, "$1", false);
            // (ahead of a change to them, and in the order of their ids, as other writers
            // take them: a record changed meanwhile is read again once it is locked, and one
            // that no longer refers to this one is left alone)
            let ordered = !time_series::compressed(&other);
            // (the change that follows the lock then finds them by their ids, without reading
            // the table for the relation again)
            let by_id = all_locked(core, &c, &other);

            // records no hook sees and nothing refers to go by one statement (unless the walk is
            // at its depth limit, which the walk below reports)
            if options.cascade_delete
                && depth < MAX_CASCADE_DEPTH
                && deleted_in_bulk(core, registry, &other)
            {
                // (their ids: the files and the totals of what the walk deleted are settled from them)
                let ids = if ordered {
                    // (the lock waits for other writers as the delete that follows would)
                    let bound = crate::db::lift_statement_timeout(tx).await?;
                    let lock = "FOR UPDATE";
                    let locked =
                        lock_referring(tx, &table, &matches, &id, &[], lock, by_id).await?;
                    let ids = match locked {
                        Some(none) if none.is_empty() => none,
                        Some(locked) => {
                            delete_rows(tx, &other, "id = ANY($1::text[])", &[&locked]).await?
                        }
                        None => delete_rows(tx, &other, &matches, &[&id]).await?,
                    };
                    crate::db::restore_statement_timeout(tx, &bound).await?;
                    ids
                } else {
                    delete_in_bulk(tx, &other, &matches, &[&id]).await?
                };
                walk.visited
                    .extend(ids.into_iter().map(|ref_id| (other.id.clone(), ref_id)));
                continue;
            }
            if options.cascade_delete {
                let rows = tx
                    .query(
                        &format!("SELECT id FROM {table} WHERE {matches} ORDER BY id"),
                        &[&id],
                    )
                    .await?;
                for row in rows {
                    let ref_id: String = row.get(0);
                    // one the walk has already reached (cascades that form a cycle) is being
                    // deleted: its hooks have run, and it may be locked by now
                    if walk.visited.contains(&(other.id.clone(), ref_id.clone())) {
                        continue;
                    }
                    // (a scope of its own, for `original()` of this record in its hooks)
                    crate::records::hook_state::updating(async {
                        // a cascaded delete runs the model hooks too (an error cancels it all)
                        let hooks = &core.hooks;
                        let mut current = Map::new();
                        if hooks.on_record_delete.has_handlers(Some(&other))
                            || hooks.on_record_delete_execute.has_handlers(Some(&other))
                        {
                            let stored = all_fields(&other);
                            let found = tx
                                .query_opt(
                                    &format!(
                                        "SELECT {} FROM {table} {ALIAS} WHERE {ALIAS}.id = $1::text",
                                        select_list(&stored)
                                    ),
                                    &[&ref_id],
                                )
                                .await?;
                            if let Some(found) = found {
                                let mut record = row_values(&stored, &found)?;
                                record.remove(FIELD_PASSWORD);
                                for key in SECRET_FIELDS {
                                    record.remove(key);
                                }
                                current = record.clone();
                                crate::records::hook_state::set_original(&other, &current);
                                let e = crate::hooks::RecordEvent {
                                    core: core.clone(),
                                    collection: other.clone(),
                                    record,
                                };
                                run_to_the_write(&core.hooks.on_record_delete, &other, e).await?;
                            }
                        }
                        let hook = &hooks.on_record_delete_execute;
                        let cascade = other.clone();
                        let walk = &mut *walk;
                        let (field, referred) = (field.clone(), id.clone());
                        execute_hook(core, hook, &other, current.clone(), |_| async move {
                            // locked once its hooks have run (they may still save it from a
                            // transaction of their own); moved away meanwhile, it stays
                            if !still_refers(tx, &cascade, &field, &ref_id, &referred).await? {
                                return Ok(((), current));
                            }
                            delete_with_references(
                                core,
                                tx,
                                registry,
                                cascade,
                                ref_id,
                                depth + 1,
                                walk,
                            )
                            .await?;
                            Ok(((), current))
                        })
                        .await?;
                        Ok::<_, ApiError>(())
                    })
                    .await?;
                }
                continue;
            }

            // A record that goes too (it refers to itself, or the cascades remove it, whichever
            // of them the walk reaches first) doesn't count against a minimum, and it is not
            // touched here, through any of its relations (an optional one would lock it as well):
            // its delete hook may still save it, from a transaction of its own. What is left of
            // it when the walk is done is handled then (DeleteWalk::finish).
            let mut going = Vec::new();
            if other.id == c.id || walk.removes_any(&other.id) {
                for row in tx
                    .query(&format!("SELECT id FROM {table} WHERE {matches}"), &[&id])
                    .await?
                {
                    let ref_id: String = row.get(0);
                    if (other.id == c.id && ref_id == id) || walk.removes(&other.id, &ref_id) {
                        going.push(ref_id);
                    }
                }
            }
            // the minimum is judged on what the update writes, so a record that starts referring
            // to this one after the read above is checked too
            let locked = if ordered {
                let lock = "FOR NO KEY UPDATE";
                lock_referring(tx, &table, &matches, &id, &going, lock, by_id).await?
            } else {
                None
            };
            let referring = match &locked {
                Some(locked) => Referring::Locked(locked),
                _ if going.is_empty() => Referring::All,
                _ => Referring::Except(&going),
            };
            // (nothing to change when the lock found nothing)
            if !matches!(referring, Referring::Locked([])) {
                let ids = [id.clone()];
                clear_references(
                    tx,
                    &other,
                    field,
                    options,
                    &ids,
                    referring,
                    &mut walk.changes,
                )
                .await?;
            }
            if !going.is_empty() {
                walk.deferred
                    .entry((other.id.clone(), field.name.clone()))
                    .or_default()
                    .insert(id.clone());
            }
        }

        let fields = all_fields(&c);
        let deleted = tx
            .query_opt(
                &format!(
                    "DELETE FROM {} AS {ALIAS} WHERE {ALIAS}.\"id\" = $1::text RETURNING {}",
                    table_ref(&c.name),
                    select_list(&fields)
                ),
                &[&id],
            )
            .await?;
        if let Some(row) = deleted {
            walk.changes
                .record(&c, Action::Delete, || row_values(&fields, &row))
                .await?;
            if c.is_auth() {
                delete_sign_in_data(tx, &c.id, &[id]).await?;
            }
        }
        Ok(())
    })
}
