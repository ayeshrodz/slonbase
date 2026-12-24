//! `GET /api/collections/{collection}/aggregate`: counts, sums and the like over the records a
//! caller could list, grouped by fields and by spans of time.
//!
//! The collection's list rule and the `filter` are applied exactly as for a list, and only
//! fields a list would show the caller can be grouped or added up. Where a hook can change
//! what a list shows, only superusers may aggregate: a hook can't be applied to a total.

use super::*;
use crate::collections::model::{Field, Storage};
use crate::datetime;
use crate::extract::ListBody;
use tokio_postgres::error::SqlState;

/// The most fields or spans a request may group by.
const MAX_GROUPS: usize = 5;
/// The most values a request may compute.
const MAX_VALUES: usize = 20;
/// The longest name a column may be given with `as` (PostgreSQL's longest identifier).
const MAX_NAME: usize = 63;

/// One column of the answer.
struct Column {
    name: String,
    /// The SQL over the collection's rows.
    sql: String,
    /// How the result is written as JSON, given the column's name.
    output: Output,
    /// Text ordered byte by byte, as filters compare it, unless it ignores case.
    collate: bool,
}

#[derive(Clone, Copy)]
enum Output {
    /// As PostgreSQL turns it to JSON.
    Plain,
    /// A `numeric`, as a string: a float would round it.
    Exact,
    /// In the records' date format (empty for no date).
    Date,
    /// The same, for the least or greatest of none: null.
    MaybeDate,
}

/// Splits a parameter at the commas that aren't inside parentheses.
fn split_items(value: &str) -> Vec<&str> {
    let (mut depth, mut start, mut items) = (0usize, 0, Vec::new());
    for (i, c) in value.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    items.push(&value[start..]);
    items
        .into_iter()
        .map(str::trim)
        .filter(|i| !i.is_empty())
        .collect()
}

/// `expr [as name]`.
fn named(item: &str) -> Result<(&str, Option<&str>), String> {
    let Some((expression, name)) = item.rsplit_once(" as ") else {
        return Ok((item, None));
    };
    let name = name.trim();
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(format!("{name:?} isn't a name."));
    }
    Ok((expression.trim(), Some(name)))
}

/// `function(a, b)`, or `None` for a bare name.
fn parse_call(expression: &str) -> Option<(&str, Vec<&str>)> {
    let (function, rest) = expression.split_once('(')?;
    let args = rest.strip_suffix(')')?;
    Some((function.trim(), split_items(args)))
}

/// A field a caller may group or add up: one a list shows them, holding one value.
fn usable_field<'a>(c: &'a Collection, name: &str, superuser: bool) -> Result<&'a Field, String> {
    let usable = |f: &&Field| {
        !f.is_secret()
            && (superuser || !f.hidden)
            // (whether an account's email is shown is that account's choice, record by record)
            && (superuser || !(c.is_auth() && f.name == "email"))
    };
    let field = c
        .field(name)
        .filter(usable)
        .ok_or_else(|| format!("There is no field {name:?}."))?;
    let single = matches!(
        field.storage(),
        Storage::Text
            | Storage::Number
            | Storage::Integer
            | Storage::Decimal
            | Storage::Bool
            | Storage::Date
    );
    if !single || matches!(field.kind, FieldKind::File(_)) {
        return Err(format!("{name:?} can't be grouped or computed with."));
    }
    Ok(field)
}

fn column_sql(field: &Field) -> String {
    format!("{ALIAS}.{}", quote_ident(&field.name))
}

/// `date_bin`'s span, e.g. `15 minutes`, as an interval literal made of what was read.
fn span(text: &str) -> Result<String, String> {
    let text = text.trim_matches(['\'', '"']).trim();
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (count, unit) = text.split_at(digits);
    let unit = unit.trim();
    let unit = unit.strip_suffix('s').unwrap_or(unit);
    match count.parse::<u32>() {
        Ok(count @ 1..=100_000) if ["second", "minute", "hour", "day", "week"].contains(&unit) => {
            Ok(format!("INTERVAL '{count} {unit}'"))
        }
        _ => Err(format!(
            "{text:?} isn't a span: a number of seconds, minutes, hours, days or weeks."
        )),
    }
}

/// An item of `groupBy`: a field, or a span of a date field.
fn group_column(c: &Collection, item: &str, superuser: bool) -> Result<Column, String> {
    let (expression, name) = named(item)?;
    let date = |name: &str| {
        let field = usable_field(c, name, superuser)?;
        if field.storage() == Storage::Date {
            Ok(field)
        } else {
            Err(format!("{name:?} isn't a date."))
        }
    };
    let (field, sql, output) = match parse_call(expression) {
        None => {
            let field = usable_field(c, expression, superuser)?;
            let output = match field.storage() {
                Storage::Date => Output::Date,
                Storage::Decimal => Output::Exact,
                _ => Output::Plain,
            };
            (field, column_sql(field), output)
        }
        Some(("date_trunc", args)) => {
            let [unit, of] = args[..] else {
                return Err("date_trunc() takes a unit and a date field.".into());
            };
            let unit = unit.trim_matches(['\'', '"']);
            let units = ["minute", "hour", "day", "week", "month", "quarter", "year"];
            let unit = units
                .into_iter()
                .find(|u| *u == unit)
                .ok_or_else(|| format!("{unit:?} isn't a unit of date_trunc()."))?;
            let field = date(of)?;
            let sql = format!("date_trunc('{unit}', {}, 'UTC')", column_sql(field));
            (field, sql, Output::Date)
        }
        Some(("date_bin", args)) => {
            let [width, of] = args[..] else {
                return Err("date_bin() takes a span and a date field.".into());
            };
            let field = date(of)?;
            // (from a Monday's midnight, so that weeks and days start where one would think)
            let sql = format!(
                "date_bin({}, {}, TIMESTAMPTZ '2000-01-03 00:00:00+00')",
                span(width)?,
                column_sql(field)
            );
            (field, sql, Output::Date)
        }
        Some((function, _)) => return Err(format!("Can't group by {function}().")),
    };
    Ok(Column {
        name: name.unwrap_or(&field.name).to_string(),
        collate: field.storage() == Storage::Text && !field.is_case_insensitive(),
        sql,
        output,
    })
}

/// An item of `aggregate`.
fn value_column(c: &Collection, item: &str, superuser: bool) -> Result<Column, String> {
    let (expression, name) = named(item)?;
    let Some((function, args)) = parse_call(expression) else {
        return Err(format!("{expression:?} isn't a function."));
    };
    if function == "count" && args.is_empty() {
        return Ok(Column {
            name: name.unwrap_or("count").to_string(),
            sql: "count(*)".into(),
            output: Output::Plain,
            collate: false,
        });
    }
    let [of] = args[..] else {
        return Err(format!("{function}() takes one field."));
    };
    let field = usable_field(c, of, superuser)?;
    let column = column_sql(field);
    let storage = field.storage();
    let number = matches!(
        storage,
        Storage::Number | Storage::Integer | Storage::Decimal
    );
    let (sql, output) = match function {
        "count_distinct" => (format!("count(DISTINCT {column})"), Output::Plain),
        "sum" if number => match storage {
            // (PostgreSQL adds bigints up as a numeric)
            Storage::Integer => (format!("sum({column})::bigint"), Output::Plain),
            Storage::Decimal => (format!("sum({column})"), Output::Exact),
            _ => (format!("sum({column})"), Output::Plain),
        },
        "avg" if number => (format!("avg({column})::double precision"), Output::Plain),
        "min" | "max" => match storage {
            Storage::Decimal => (format!("{function}({column})"), Output::Exact),
            Storage::Date => (format!("{function}({column})"), Output::MaybeDate),
            Storage::Bool => return Err(format!("{function}() can't take a boolean.")),
            // (byte by byte, as filters compare text and the groups are sorted)
            Storage::Text if !field.is_case_insensitive() => {
                (format!("{function}({column} COLLATE \"C\")"), Output::Plain)
            }
            _ => (format!("{function}({column})"), Output::Plain),
        },
        "sum" | "avg" => return Err(format!("{function}() takes a number field.")),
        _ => return Err(format!("There is no function {function}().")),
    };
    Ok(Column {
        name: name
            .map(str::to_string)
            .unwrap_or_else(|| format!("{function}_{}", field.name)),
        sql,
        output,
        collate: false,
    })
}

/// The name of the `i`th column in the query: a requested name can be longer than PostgreSQL
/// keeps of an identifier, and two such names could end up the same.
fn alias(i: usize) -> String {
    format!("__a.c{i}")
}

/// The `ORDER BY` of the answer: the `sort` parameter's names, else the groups.
fn order_terms(sort: &str, columns: &[Column], groups: usize) -> Result<Vec<String>, String> {
    let by = |i: usize, descending: bool| {
        let collate = if columns[i].collate {
            " COLLATE \"C\""
        } else {
            ""
        };
        let direction = if descending {
            "DESC NULLS LAST"
        } else {
            "ASC NULLS FIRST"
        };
        format!("{}{collate} {direction}", alias(i))
    };
    let mut terms = Vec::new();
    for item in split_items(sort) {
        let (name, descending) = match item.strip_prefix('-') {
            Some(name) => (name, true),
            None => (item.strip_prefix('+').unwrap_or(item), false),
        };
        let i = columns
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| format!("{name:?} isn't a column of the answer."))?;
        terms.push(by(i, descending));
    }
    // then by the groups, so that pages don't overlap
    terms.extend((0..groups).map(|i| by(i, false)));
    Ok(terms)
}

/// The columns asked for: the groups first, then the values.
fn answer_columns(
    c: &Collection,
    query: &HashMap<String, String>,
    superuser: bool,
) -> Result<(Vec<Column>, usize), String> {
    let param = |name: &str| query.get(name).map(String::as_str).unwrap_or_default();
    let groups = split_items(param("groupBy"));
    let values = split_items(param("aggregate"));
    if groups.len() > MAX_GROUPS || values.len() > MAX_VALUES {
        return Err(format!(
            "At most {MAX_GROUPS} groups and {MAX_VALUES} values."
        ));
    }
    let mut columns = Vec::new();
    for item in &groups {
        columns.push(group_column(c, item, superuser)?);
    }
    for item in &values {
        columns.push(value_column(c, item, superuser)?);
    }
    if values.is_empty() {
        columns.push(value_column(c, "count()", superuser)?);
    }
    let mut names = std::collections::HashSet::new();
    if let Some(column) = columns.iter().find(|c| !names.insert(c.name.as_str())) {
        if values.is_empty() {
            // (only the default count() was added to it)
            return Err(format!(
                "A group is called {:?}, like the default count(): name one of them with `as`.",
                column.name
            ));
        }
        return Err(format!("Two columns are called {:?}.", column.name));
    }
    Ok((columns, groups.len()))
}

/// `POST /api/collections/{collection}/aggregate`: [`aggregate`], with its parameters in the
/// body (see `query`).
pub async fn aggregate_posted(
    state: State<Arc<App>>,
    collection: Path<String>,
    headers: HeaderMap,
    auth: RequestAuth,
    ListBody(query): ListBody,
) -> Result<Response, ApiError> {
    // (`picker::layer` reads `fields` from the address)
    let fields = query.get("fields").cloned();
    let answer = aggregate(state, collection, Query(query), Method::GET, headers, auth).await?;
    Ok(crate::picker::apply_fields(answer, fields).await)
}

/// `GET /api/collections/{collection}/aggregate`
pub async fn aggregate(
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

    let Listing {
        paging,
        mut params,
        where_sql,
        ..
    } = listing(&c, &query, &auth, &request)?;
    if !superuser
        && (core.hooks.on_records_list_request.has_handlers(Some(&c))
            || core.hooks.on_record_enrich.has_handlers(Some(&c)))
    {
        return Err(ApiError::forbidden(
            "Hooks change what this collection's lists show: only superusers can aggregate it.",
        ));
    }

    let (columns, groups) = answer_columns(&c, &query, superuser).map_err(ApiError::bad_request)?;
    let sort = query.get("sort").map(String::as_str).unwrap_or_default();
    let order = order_terms(sort, &columns, groups)
        .map_err(|e| ApiError::bad_request(format!("Invalid sort parameter: {e}")))?;

    let inner: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} AS c{i}", c.sql))
        .collect();
    let outer: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let column = alias(i);
            match c.output {
                Output::Plain => format!("to_jsonb({column})"),
                Output::Exact => format!("to_jsonb({column}::text)"),
                Output::Date => {
                    format!("to_jsonb(COALESCE({}, ''))", datetime::sql_format(&column))
                }
                Output::MaybeDate => format!("to_jsonb({})", datetime::sql_format(&column)),
            }
        })
        .collect();
    let group_by = if groups == 0 {
        String::new()
    } else {
        let numbers: Vec<String> = (1..=groups).map(|i| i.to_string()).collect();
        format!(" GROUP BY {}", numbers.join(", "))
    };
    let order = if order.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order.join(", "))
    };
    let Paging { page, per_page } = paging;
    let limit = params.push(per_page.to_string());
    let skip = params.push(paging.offset().to_string());
    let sql = format!(
        "SELECT {} FROM (SELECT {} FROM {} {ALIAS} WHERE {where_sql}{group_by}) __a{order} \
         LIMIT {limit}::bigint OFFSET {skip}::bigint",
        outer.join(", "),
        inner.join(", "),
        table_ref(&c.name)
    );

    let client = core.db().get().await?;
    let rows = client.query_text(&sql, &params).await.map_err(|e| {
        match e.as_db_error() {
            // a total too large for its type
            Some(db) if *db.code() == SqlState::NUMERIC_VALUE_OUT_OF_RANGE => {
                ApiError::bad_request(format!("Can't be computed: {}.", db.message()))
            }
            _ => ApiError::from(e),
        }
    })?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let item = columns.iter().enumerate().map(|(i, c)| {
                let value = row.get::<_, Option<Value>>(i).unwrap_or(Value::Null);
                (c.name.clone(), value)
            });
            Value::Object(item.collect())
        })
        .collect();
    Ok(
        Json(serde_json::json!({ "page": page, "perPage": per_page, "items": items }))
            .into_response(),
    )
}
