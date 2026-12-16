//! Listing and viewing records: `GET /api/collections/{collection}/records` and
//! `GET /api/collections/{collection}/records/{id}`.

use super::*;
use crate::filter::{SortKey, sort_keys};
use crate::records::cursor::Keyset;

/// `GET /api/collections/{collection}/records`
pub async fn list(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = find_collection(&core.registry(), &collection)?;
    let request = request_info(&method, &query, &headers, None, &auth, &core.registry());
    let superuser = auth.is_superuser();

    let page = query
        .get("page")
        .and_then(|p| p.parse::<i64>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let per_page = query
        .get("perPage")
        .and_then(|p| p.parse::<i64>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(DEFAULT_PER_PAGE)
        .min(MAX_PER_PAGE);
    let skip_total = query
        .get("skipTotal")
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "t"));
    let offset = (page - 1).saturating_mul(per_page);

    let mut params = Params::default();
    let mut conditions = Vec::new();
    if let Some(rule) = rule_sql(&c, RuleAction::List, &auth, &request, &mut params)? {
        conditions.push(rule);
    }
    // (parsed once: the sort reads its fts() calls for @rank)
    let filter = query
        .get("filter")
        .filter(|f| !f.trim().is_empty())
        .map(|f| crate::filter::parse(f))
        .transpose()
        .map_err(bad_filter)?;
    if let Some(filter) = &filter {
        let scope = Scope {
            collection: &c,
            alias: ALIAS,
            request: &request,
            allow_hidden: superuser,
        };
        conditions.push(compile(filter, &scope, &mut params).map_err(bad_filter)?);
    }
    let where_sql = if conditions.is_empty() {
        "TRUE".to_string()
    } else {
        conditions.join(" AND ")
    };
    // the count only uses the WHERE parameters (unused ones would fail to prepare)
    let count_params = params;
    let sort = query.get("sort").map(String::as_str).unwrap_or_default();
    let (order, mut params) = sort_keys(
        sort,
        &Scope {
            collection: &c,
            alias: ALIAS,
            request: &request,
            allow_hidden: superuser,
        },
        &count_params,
        filter.as_ref(),
    )
    .map_err(|e| ApiError::bad_request(format!("Invalid sort parameter: {e}.")))?;

    let email_visible = email_visible_sql(&c, &auth, &request, &mut params)?;

    let fields = visible_fields(&c, superuser);
    let table = table_ref(&c.name);
    let mut select = output_select(&fields, &email_visible);
    let order_by: Vec<String> = order.iter().map(SortKey::order_by).collect();
    // with `cursor`, a page starts after the record the last one ended with, and one row
    // more than it holds says whether there is another
    let keyset = match query.get("cursor") {
        Some(raw) => Some(Keyset::new(
            &core.auth_secret(),
            &c,
            &auth,
            sort,
            &order,
            raw,
        )?),
        None => None,
    };
    let order_by = order_by.join(", ");
    let mut items_where = where_sql.clone();
    // the records a second query takes when the first one's run out (see `After::nulls`)
    let mut tail = None;
    if let Some(keyset) = &keyset {
        select = format!("{select}, {}", keyset.select());
        let tail_params = params.clone();
        if let Some(after) = keyset.after(&mut params) {
            items_where = format!("{where_sql} AND {}", after.condition);
            tail = after.nulls.map(|nulls| (nulls, tail_params));
        }
    }
    // a page of the records `condition` matches (the tail query's too)
    let items_query = |condition: &str, limit: &str| {
        format!(
            "SELECT {select} FROM {table} {ALIAS} WHERE {condition} ORDER BY {order_by} LIMIT {limit}::bigint"
        )
    };
    // as parameters, so every page shares one prepared statement
    let limit = params.push((per_page + i64::from(keyset.is_some())).to_string());
    let skip = params.push(if keyset.is_some() { 0 } else { offset }.to_string());
    let items_sql = format!(
        "{} OFFSET {skip}::bigint",
        items_query(&items_where, &limit)
    );
    // (a cursor's pages have no number)
    let page = if keyset.is_some() { 1 } else { page };
    let count_sql = format!("SELECT count(*) FROM {table} {ALIAS} WHERE {where_sql}");
    // a total counted before, while no data changed (see `count_cache`)
    let registry = core.registry();
    let count_key = (!skip_total
        && !c.is_view()
        && !count_params.time_dependent()
        && !registry
            .all()
            .iter()
            .any(|v| v.is_view() && where_sql.contains(&table_ref(&v.name))))
    .then(|| crate::count_cache::CountCache::key(&count_sql, &count_params.0))
    .flatten();
    // the collections the count reads: its own, and the ones its rule and filter join
    let read = std::iter::once(c.id.clone())
        .chain(
            registry
                .all()
                .iter()
                .filter(|o| o.id != c.id && where_sql.contains(&table_ref(&o.name)))
                .map(|o| o.id.clone()),
        )
        .collect::<Vec<_>>();
    let stamp = core.counts.stamp(&read);
    let cached = count_key.as_deref().and_then(|key| core.counts.get(key));

    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))?;
    // pipelined on the same connection
    let (rows, total) = match (skip_total, cached) {
        (true, _) => (
            client
                .query_text(&items_sql, &params)
                .await
                .map_err(db_error)?,
            -1,
        ),
        (false, Some(total)) => (
            client
                .query_text(&items_sql, &params)
                .await
                .map_err(db_error)?,
            total,
        ),
        (false, None) => {
            let (rows, count) = tokio::try_join!(
                client.query_text(&items_sql, &params),
                client.query_text_one(&count_sql, &count_params)
            )
            .map_err(db_error)?;
            let total = count.get::<_, i64>(0);
            if let Some(key) = count_key {
                core.counts.put(key, read, stamp, total);
            }
            (rows, total)
        }
    };

    let mut rows = rows;
    if let Some((nulls, mut tail_params)) = tail {
        let wanted = per_page + 1 - rows.len() as i64;
        if wanted > 0 {
            let limit = tail_params.push(wanted.to_string());
            let sql = items_query(&format!("{where_sql} AND {nulls}"), &limit);
            rows.extend(
                client
                    .query_text(&sql, &tail_params)
                    .await
                    .map_err(db_error)?,
            );
        }
    }
    drop(client);
    let next_cursor = match &keyset {
        Some(keyset) => {
            let more = rows.len() as i64 > per_page;
            rows.truncate(per_page as usize);
            Some(match rows.last() {
                Some(last) if more => keyset.next(last).map_err(ApiError::internal)?,
                _ => String::new(),
            })
        }
        None => None,
    };
    let total_pages = if total < 0 {
        -1
    } else {
        (total + per_page - 1) / per_page
    };
    // nothing changes the records on the way out: written straight from the rows
    if !core.hooks.on_records_list_request.has_handlers(Some(&c))
        && !core.hooks.on_record_enrich.has_handlers(Some(&c))
        && !query.contains_key("expand")
        && query.get("fields").is_none_or(|f| f.trim().is_empty())
    {
        let items: Vec<_> = rows
            .iter()
            .map(|row| super::super::access::RecordRow::new(&c, &fields, row, &email_visible))
            .collect();
        return Ok(Json(ListPage {
            page,
            per_page,
            total_items: total,
            total_pages,
            cursor: next_cursor,
            items,
        })
        .into_response());
    }
    let items: Vec<Value> = rows
        .iter()
        .map(|row| output_record(&c, &fields, row, &email_visible))
        .collect();
    let e = RecordsListEvent {
        core: core.clone(),
        collection: c.clone(),
        records: items,
        page,
        per_page,
        total_items: total,
        total_pages,
        auth,
        request: Arc::new(request),
        response: None,
    };
    let mut e = core
        .hooks
        .on_records_list_request
        .trigger(Some(&c), e, |e| async { Ok(e) })
        .await?;
    if let Some(response) = e.response {
        return Ok(response);
    }
    enrich(&core, &e.request, &c, &mut e.records).await?;
    expand_records(
        &core,
        &e.auth,
        &e.request,
        &c,
        &mut e.records,
        &query,
        expand::Budget::REQUEST,
        None,
    )
    .await?;
    // `fields` here rather than in `picker::layer`, which would parse the answer again
    let mut items = Value::Array(e.records);
    let picked = match fields_param(&query)? {
        Some(fields) => {
            items = fields.pick_items_off_thread(items).await;
            true
        }
        None => false,
    };
    let Value::Array(items) = items else {
        unreachable!()
    };
    let mut response = Json(ListPage {
        page: e.page,
        per_page: e.per_page,
        total_items: e.total_items,
        total_pages: e.total_pages,
        cursor: next_cursor,
        items,
    })
    .into_response();
    if picked {
        response.extensions_mut().insert(crate::picker::Picked);
    }
    Ok(response)
}

/// A page of a records list.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListPage<T> {
    page: i64,
    per_page: i64,
    total_items: i64,
    total_pages: i64,
    /// What `cursor` asks for the next page with, `""` on the last; only for a request
    /// that has `cursor`.
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    items: Vec<T>,
}

/// `GET /api/collections/{collection}/records/{id}`
pub async fn view(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = find_collection(&core.registry(), &collection)?;
    let request = request_info(&method, &query, &headers, None, &auth, &core.registry());

    let mut params = Params::default();
    let id_param = params.push(id);
    let mut where_sql = format!("{ALIAS}.\"id\" = {id_param}");
    if let Some(rule) = rule_sql(&c, RuleAction::View, &auth, &request, &mut params)? {
        where_sql = format!("{where_sql} AND {rule}");
    }
    let email_visible = email_visible_sql(&c, &auth, &request, &mut params)?;

    let fields = visible_fields(&c, auth.is_superuser());
    let sql = format!(
        "SELECT {} FROM {} {ALIAS} WHERE {where_sql} LIMIT 1",
        output_select(&fields, &email_visible),
        table_ref(&c.name)
    );
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))?;
    let row = client
        .query_text_opt(&sql, &params)
        .await
        .map_err(db_error)?
        .ok_or_else(ApiError::not_found)?;

    drop(client);
    // nothing changes the record on the way out: written straight from the row, as lists are
    // (`fields` is applied to the answer by `picker::layer` either way)
    if !core.hooks.on_record_view_request.has_handlers(Some(&c))
        && !core.hooks.on_record_enrich.has_handlers(Some(&c))
        && !query.contains_key("expand")
    {
        return Ok(Json(super::super::access::RecordRow::new(
            &c,
            &fields,
            &row,
            &email_visible,
        ))
        .into_response());
    }
    let record = output_record(&c, &fields, &row, &email_visible);
    let e = RecordRequestEvent {
        core: core.clone(),
        collection: c.clone(),
        record: into_map(record),
        auth,
        request: Arc::new(request),
        response: None,
    };
    let e = core
        .hooks
        .on_record_view_request
        .trigger(Some(&c), e, |e| async { Ok(e) })
        .await?;
    record_response(&core, e, &query, false).await
}
/// The request's parsed `fields` parameter; a 400 like PocketBase's when it can't be parsed.
pub(super) fn fields_param(
    query: &HashMap<String, String>,
) -> Result<Option<crate::picker::Fields>, ApiError> {
    match query.get("fields").filter(|f| !f.is_empty()) {
        None => Ok(None),
        Some(raw) => crate::picker::Fields::parse(raw).map(Some).map_err(|_| {
            ApiError::bad_request("Something went wrong while processing your request.")
        }),
    }
}
