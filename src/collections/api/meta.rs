//! The collections' helper endpoints: trying a view query, the scaffolds, record counts, the
//! OAuth2 providers and the time-series engines.

use super::*;

/// `POST /api/collections/meta/dry-run-view`: the fields a view query would have and a sample
/// of its records (10), without saving anything, as PocketBase answers. The query runs like a
/// view's does, so this needs the SQL console too; it runs read-only, with a time limit, in a
/// transaction that's rolled back.
pub async fn dry_run_view(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    require_view_owner(&core, &auth)?;
    let query = body
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if query.trim().is_empty() {
        let mut errors = crate::validation::Errors::new();
        errors.add("query", "validation_required", "Cannot be blank.");
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    if let Err(message) = super::super::view::check_query(&query) {
        // as PocketBase answers a query its database refuses
        return Err(ApiError::bad_request(format!(
            "Invalid view query. Raw error: \n{message}"
        )));
    }
    if !core.sql_console {
        return Err(ApiError::forbidden(
            "View queries run SQL with the database role's privileges, so trying them needs the \
             SQL console: start slonbase with --sql-console.",
        ));
    }
    let mut client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    // The query may leave session state behind that a rollback doesn't undo (an advisory lock
    // taken by `pg_advisory_lock()`, say), and previews run as the query is typed: the
    // connection is closed afterwards instead of going back to the pool.
    let ran = async {
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        tx.batch_execute(&format!(
            "{}; SET LOCAL statement_timeout = '15s'",
            super::super::view::SEARCH_PATH
        ))
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
        // the fields are found as slonbase's role (they come with what slonbase knows of the
        // collections a query reads)...
        let fields = super::super::view::infer_fields(&tx, &query, &[])
            .await
            .map_err(|message| {
                ApiError::bad_request(format!("Invalid view query. Raw error: \n{message}"))
            })?;
        // ...and the query runs as the console's role, when one is set, as the console's do
        if let Some(set_role) = crate::sql_console::console_role(&core) {
            tx.batch_execute(&set_role)
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
        }
        let sample_sql = super::super::view::sample(&query, &fields, 10);
        let invalid = |e: tokio_postgres::Error| {
            let message = e
                .as_db_error()
                .map(|db| db.message().to_string())
                .unwrap_or_else(|| e.to_string());
            ApiError::bad_request(format!("Invalid view query. Raw error: \n{message}"))
        };
        // (or on a connection of the console's own login, which the query can't leave)
        let rows = if core.sql_console_pool.is_some() {
            let _ = tx.rollback().await;
            let mut console = crate::sql_console::console_client(&core).await?;
            let sampled = async {
                let ctx = console
                    .build_transaction()
                    .read_only(true)
                    .start()
                    .await
                    .map_err(|e| ApiError::internal(e.into()))?;
                ctx.batch_execute(&format!(
                    "{}; SET LOCAL statement_timeout = '15s'",
                    super::super::view::SEARCH_PATH
                ))
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
                let rows = ctx.query(&sample_sql, &[]).await.map_err(invalid);
                let _ = ctx.rollback().await;
                rows
            }
            .await;
            let _ = deadpool_postgres::Object::take(console);
            sampled?
        } else {
            tx.query(&sample_sql, &[]).await.map_err(invalid)?
        };
        Ok::<_, ApiError>((fields, rows))
    }
    .await;
    let _ = deadpool_postgres::Object::take(client);
    let (fields, rows) = ran?;
    let temp = parse(Map::from_iter([
        (
            "id".to_string(),
            json!(format!("pbc_{}", crate::ids::random_id(10))),
        ),
        ("type".to_string(), json!("view")),
        (
            "name".to_string(),
            json!(format!("temp_view_{}", crate::ids::random_id(5))),
        ),
    ]))?;
    let refs: Vec<&super::super::model::Field> = fields.iter().collect();
    let mut ids = std::collections::HashSet::new();
    let mut sample = Vec::with_capacity(rows.len());
    for row in &rows {
        let record = crate::records::store::record_json(
            &temp,
            crate::records::store::row_values(&refs, row),
        );
        let id = record["id"].as_str().unwrap_or_default().to_string();
        // a quick hint, as PocketBase gives (not a guarantee: only the sample is looked at)
        if id.is_empty() {
            return Err(ApiError::bad_request(
                "Invalid view query. Raw error: \nthe query could return records with empty or invalid ids",
            ));
        }
        if !ids.insert(id) {
            return Err(ApiError::bad_request(
                "Invalid view query. Raw error: \nthe query could return records with non-unique ids",
            ));
        }
        sample.push(record);
    }
    Ok(Json(json!({ "fields": fields, "sample": sample })))
}

/// `GET /api/collections/meta/scaffolds`: the default definition of each collection type
/// (used by the dashboard for new collections).
pub async fn scaffolds(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    app.core()?;
    auth.require_superuser()?;
    let scaffold = |kind: &str| {
        let mut c =
            parse(Map::from_iter([("type".to_string(), json!(kind))])).expect("valid scaffold");
        // the only errors are about the empty name
        let _ = validate::prepare(&mut c, None, &Registry::default());
        c.id.clear();
        c.name.clear();
        to_json(&c)
    };
    Ok(Json(json!({
        "base": scaffold("base"),
        "auth": scaffold("auth"),
        "view": {
            "id": "", "name": "", "type": "view", "system": false, "fields": [], "indexes": [],
            "listRule": null, "viewRule": null, "createRule": null, "updateRule": null,
            "deleteRule": null, "viewQuery": "", "created": "", "updated": "",
        },
    })))
}

/// `GET /api/collections/meta/counts`: how many records each collection has, in one answer
/// (the dashboard's overview shows them): `{ "counts": { "<collection id>": n }, "estimated": [ids] }`.
/// Small tables are counted exactly; a table of more than 200,000 rows (PostgreSQL's estimate)
/// is taken at the estimate, and its id is listed in `estimated`. Views are left out.
pub async fn counts(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    let tables = crate::fleet::table_counts(&client, true)
        .await
        .map_err(ApiError::internal)?;
    let mut counts = Map::new();
    let mut estimated = Vec::new();
    for c in core.registry().all() {
        if let Some((_, n, approximate)) = tables.iter().find(|(name, _, _)| *name == c.name) {
            counts.insert(c.id.clone(), json!(n));
            if *approximate {
                estimated.push(json!(c.id));
            }
        }
    }
    Ok(Json(json!({ "counts": counts, "estimated": estimated })))
}

/// `GET /api/collections/meta/oauth2-providers`: the supported OAuth2 providers.
pub async fn oauth2_providers(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    app.core()?;
    auth.require_superuser()?;
    static PROVIDERS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../assets/oauth2-providers.json"))
            .expect("valid providers file")
    });
    Ok(Json(PROVIDERS.clone()))
}

/// `GET /api/collections/meta/time-series`: what the database offers time series besides
/// PostgreSQL's partitioning: `{ "timescaledb": null }`, or TimescaleDB's version, whether it is
/// recent enough to be used and whether it compresses
/// (`{ "timescaledb": { "version": "2.17.2", "supported": true, "compression": true } }`).
pub async fn time_series(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    let timescaledb = crate::collections::time_series::timescaledb(&client)
        .await
        .map_err(|e| ApiError::internal(e.into()))?
        .map(|(version, compression)| {
            json!({
                "version": version,
                "supported": crate::collections::time_series::timescaledb_supported(&version),
                "compression": compression,
            })
        });
    Ok(Json(json!({ "timescaledb": timescaledb })))
}
