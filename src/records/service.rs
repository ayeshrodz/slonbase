//! Record access for trusted code (hooks, custom routes and cron jobs): finding, saving
//! and deleting records without API rules. Writes go through the same validation, file
//! handling, realtime events and after-success hooks as API requests (but not the request
//! hooks).
//!
//! Records are JSON objects in the API's shape (`collectionId`, `collectionName` and the
//! fields), with hidden fields included and secrets (password hashes, token keys) left out.

use std::sync::Arc;

use deadpool_postgres::{GenericClient, Transaction};
use serde_json::{Map, Value};

use super::api::{WriteContext, create_in, delete_in, update_in};
use super::files::Upload;
use super::store::{self, ALIAS, record_json, row_values, select_list, visible_fields};
use crate::auth::RequestAuth;
use crate::collections::model::{Collection, FIELD_PASSWORD};
use crate::collections::schema::table_ref;
use crate::collections::store::Registry;
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::filter::{Params, RequestInfo, Scope, compile_sort, to_sql_for_job, to_sql_with_params};
use crate::ledger::Ledger;
use crate::records::unit::RecordWrite;

pub type Record = Map<String, Value>;

/// Keys of API records that aren't fields.
const NON_FIELD_KEYS: [&str; 3] = ["collectionId", "collectionName", "expand"];

fn into_record(record: Value) -> Record {
    match record {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A request as trusted code makes it, seeing `registry`.
fn system_request(method: &str, registry: Arc<Registry>) -> RequestInfo {
    let mut request = RequestInfo::new(method);
    request.registry = Some(registry);
    request
}

/// Whose filter is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterOf {
    /// A hook's, or other trusted code's.
    Code,
    /// A stored job's, which changes or deletes what it matches.
    Job,
}

fn filter_sql(
    of: FilterOf,
    c: &Collection,
    filter: &str,
    values: &Map<String, Value>,
    request: &RequestInfo,
    params: &mut Params,
) -> Result<String, ApiError> {
    if filter.trim().is_empty() {
        return Ok("TRUE".into());
    }
    let scope = Scope {
        collection: c,
        alias: ALIAS,
        request,
        allow_hidden: true,
    };
    match of {
        FilterOf::Code => to_sql_with_params(filter, values, &scope, params),
        FilterOf::Job => to_sql_for_job(filter, values, &scope, params),
    }
    .map_err(|e| ApiError::bad_request(format!("Invalid filter: {e}.")))
}

/// A record by id, or `None`, read with `client`.
pub(crate) async fn find_by_id_in(
    client: &impl GenericClient,
    c: &Collection,
    id: &str,
) -> Result<Option<Record>, ApiError> {
    let fields = visible_fields(c, true);
    let row = client
        .query_opt(
            &format!(
                "SELECT {} FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = $1::text LIMIT 1",
                select_list(&fields),
                table_ref(&c.name)
            ),
            &[&id],
        )
        .await?;
    Ok(row
        .map(|row| row_values(&fields, &row))
        .transpose()?
        .map(|values| into_record(record_json(c, values))))
}

/// Records matching a filter, read with `client` (see [`Core::find_records_by_filter`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn find_by_filter_in(
    of: FilterOf,
    client: &impl TextQuery,
    registry: Arc<Registry>,
    c: &Collection,
    filter: &str,
    sort: &str,
    limit: i64,
    offset: i64,
    params: &Map<String, Value>,
) -> Result<Vec<Record>, ApiError> {
    let request = system_request("GET", registry);
    let mut sql_params = Params::default();
    let where_sql = filter_sql(of, c, filter, params, &request, &mut sql_params)?;
    let scope = Scope {
        collection: c,
        alias: ALIAS,
        request: &request,
        allow_hidden: true,
    };
    let parsed = crate::filter::parse_with_params(filter, params).ok();
    let (order, sql_params) = compile_sort(sort, &scope, &sql_params, parsed.as_ref())
        .map_err(|e| ApiError::bad_request(format!("Invalid sort: {e}.")))?;
    let fields = visible_fields(c, true);
    let mut sql = format!(
        "SELECT {} FROM {} {ALIAS} WHERE {where_sql} ORDER BY {}",
        select_list(&fields),
        table_ref(&c.name),
        order.join(", ")
    );
    if limit > 0 {
        sql.push_str(&format!(" LIMIT {limit}"));
    }
    if offset > 0 {
        sql.push_str(&format!(" OFFSET {offset}"));
    }
    let rows = if client.in_transaction() && crate::filter::sort::sorts_by_nearest(sort) {
        crate::filter::sort::query_nearest(client, &sql, &sql_params).await
    } else {
        client.query_text(&sql, &sql_params).await
    }?;
    Ok(rows
        .iter()
        .map(|row| Ok(into_record(record_json(c, row_values(&fields, row)?))))
        .collect::<Result<_, tokio_postgres::Error>>()?)
}

/// The number of records matching a filter, read with `client`.
pub(crate) async fn count_in(
    of: FilterOf,
    client: &impl TextQuery,
    registry: Arc<Registry>,
    c: &Collection,
    filter: &str,
    params: &Map<String, Value>,
) -> Result<i64, ApiError> {
    let request = system_request("GET", registry);
    let mut sql_params = Params::default();
    let where_sql = filter_sql(of, c, filter, params, &request, &mut sql_params)?;
    let row = client
        .query_text_one(
            &format!(
                "SELECT count(*) FROM {} {ALIAS} WHERE {where_sql}",
                table_ref(&c.name)
            ),
            &sql_params,
        )
        .await?;
    Ok(row.get(0))
}

/// Creates a record, or updates it when `data` has the id of an existing one, in `tx`.
/// The files and after-success hooks wait for `effects` to be settled.
pub(crate) async fn save_in(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    tx: &Transaction<'_>,
    c: &Collection,
    mut data: Map<String, Value>,
    uploads: Vec<Upload>,
    effects: &mut Ledger,
) -> Result<Record, ApiError> {
    for key in NON_FIELD_KEYS {
        data.remove(key);
    }
    if let Some(password) = data.get(FIELD_PASSWORD).cloned() {
        data.entry("passwordConfirm").or_insert(password);
    }
    let auth = RequestAuth::system(core);
    let mut request = system_request("POST", registry.clone());
    request.auth = auth.info();
    let ctx = WriteContext {
        core,
        registry,
        auth: &auth,
        request: &request,
    };
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let exists = !id.is_empty() && store::find_by_id(tx, c, &id).await?.is_some();
    let record = if exists {
        data.remove("id");
        update_in(&ctx, tx, c, &id, data, uploads, effects).await?
    } else {
        super::api::refuse_chosen_id(c, &data)?;
        create_in(&ctx, tx, c, data, uploads, effects).await?
    };
    Ok(into_record(record))
}

/// Deletes a record (with its cascades) in `tx`; its files go when `effects` is settled.
pub(crate) async fn delete_in_tx(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    tx: &Transaction<'_>,
    c: &Arc<Collection>,
    id: &str,
    effects: &mut Ledger,
) -> Result<(), ApiError> {
    let auth = RequestAuth::system(core);
    let request = system_request("DELETE", registry.clone());
    let ctx = WriteContext {
        core,
        registry,
        auth: &auth,
        request: &request,
    };
    delete_in(&ctx, tx, c, id, effects).await
}

impl Core {
    /// A collection by id or name.
    pub fn collection(&self, id_or_name: &str) -> Result<Arc<Collection>, ApiError> {
        self.registry().get(id_or_name).cloned().ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "Missing collection context.",
            )
        })
    }

    async fn client(&self) -> Result<deadpool_postgres::Client, ApiError> {
        self.db().get().await.map_err(ApiError::from)
    }

    /// A record by id, or `None`.
    pub async fn find_record_by_id(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<Option<Record>, ApiError> {
        let c = self.collection(collection)?;
        let client = self.client().await?;
        find_by_id_in(&client, &c, id).await
    }

    /// Records matching a filter (empty for all), with `{:name}` placeholders replaced by
    /// `params`. `sort` uses the API syntax (`-created,title`); a `limit` of 0 means no limit.
    pub async fn find_records_by_filter(
        &self,
        collection: &str,
        filter: &str,
        sort: &str,
        limit: i64,
        offset: i64,
        params: &Map<String, Value>,
    ) -> Result<Vec<Record>, ApiError> {
        self.find_by_filter(
            FilterOf::Code,
            collection,
            filter,
            sort,
            limit,
            offset,
            params,
        )
        .await
    }

    /// [`Core::find_records_by_filter`] for a stored job's filter.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn find_records_for_job(
        &self,
        collection: &str,
        filter: &str,
        sort: &str,
        limit: i64,
        offset: i64,
        params: &Map<String, Value>,
    ) -> Result<Vec<Record>, ApiError> {
        self.find_by_filter(
            FilterOf::Job,
            collection,
            filter,
            sort,
            limit,
            offset,
            params,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_by_filter(
        &self,
        of: FilterOf,
        collection: &str,
        filter: &str,
        sort: &str,
        limit: i64,
        offset: i64,
        params: &Map<String, Value>,
    ) -> Result<Vec<Record>, ApiError> {
        let c = self.collection(collection)?;
        let mut client = self.client().await?;
        if !crate::filter::sort::sorts_by_nearest(sort) {
            return find_by_filter_in(
                of,
                &client,
                self.registry(),
                &c,
                filter,
                sort,
                limit,
                offset,
                params,
            )
            .await;
        }
        // (in a transaction, for the index scan's settings: see `query_nearest`)
        let tx = client.transaction().await?;
        let records = find_by_filter_in(
            of,
            &tx,
            self.registry(),
            &c,
            filter,
            sort,
            limit,
            offset,
            params,
        )
        .await?;
        tx.commit().await?;
        Ok(records)
    }

    /// The first record matching a filter, or `None`.
    pub async fn find_first_record_by_filter(
        &self,
        collection: &str,
        filter: &str,
        params: &Map<String, Value>,
    ) -> Result<Option<Record>, ApiError> {
        Ok(self
            .find_records_by_filter(collection, filter, "", 1, 0, params)
            .await?
            .into_iter()
            .next())
    }

    /// The number of records matching a filter (empty for all).
    pub async fn count_records(
        &self,
        collection: &str,
        filter: &str,
        params: &Map<String, Value>,
    ) -> Result<i64, ApiError> {
        self.count_by_filter(FilterOf::Code, collection, filter, params)
            .await
    }

    /// [`Core::count_records`] for a stored job's filter.
    pub(crate) async fn count_records_for_job(
        &self,
        collection: &str,
        filter: &str,
        params: &Map<String, Value>,
    ) -> Result<i64, ApiError> {
        self.count_by_filter(FilterOf::Job, collection, filter, params)
            .await
    }

    async fn count_by_filter(
        &self,
        of: FilterOf,
        collection: &str,
        filter: &str,
        params: &Map<String, Value>,
    ) -> Result<i64, ApiError> {
        let c = self.collection(collection)?;
        let client = self.client().await?;
        count_in(of, &client, self.registry(), &c, filter, params).await
    }

    /// Creates a record, or updates it when `data` has the id of an existing one (then
    /// only the given fields change). Returns the saved record.
    pub async fn save_record(
        self: &Arc<Self>,
        collection: &str,
        data: Map<String, Value>,
    ) -> Result<Record, ApiError> {
        self.save_record_with_files(collection, data, Vec::new())
            .await
    }

    /// [`Core::save_record`] with uploads for file fields, keyed like multipart requests
    /// (`field` replaces the files, `field+` appends, `+field` prepends).
    pub async fn save_record_with_files(
        self: &Arc<Self>,
        collection: &str,
        data: Map<String, Value>,
        uploads: Vec<Upload>,
    ) -> Result<Record, ApiError> {
        let c = self.collection(collection)?;
        let registry = self.registry();
        let (registry, c) = (&registry, &c);
        // a save that sets a password takes a place among the writes that do, as the API's do
        // (see `password_turn`), unless it is made from inside a write, which holds a
        // connection already and may be one of those that have the places. (One whose password
        // only a hook sets takes none, and waits for its turn no longer than any other.)
        let sets_password = !crate::records::unit::inside_write()
            && crate::records::values::sets_password(c, &data);
        RecordWrite::new(self)
            .sets_password_from_code(sets_password)
            .run(move |tx, effects, _| {
                Box::pin(save_in(self, registry, tx, c, data, uploads, effects))
            })
            .await
    }

    /// Deletes a record (with its cascades and files).
    pub async fn delete_record(
        self: &Arc<Self>,
        collection: &str,
        id: &str,
    ) -> Result<(), ApiError> {
        let c = self.collection(collection)?;
        let registry = self.registry();
        let (registry, c) = (&registry, &c);
        RecordWrite::new(self)
            .run(move |tx, effects, _| Box::pin(delete_in_tx(self, registry, tx, c, id, effects)))
            .await
    }
}
